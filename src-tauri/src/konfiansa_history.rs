// Histórico do WhatsApp do disparo -> Konfiansa.
//
// A cada minuto busca no hub (VPS) as mensagens novas da instância de disparo da Evolution,
// guarda só as dos contatos que o Esfera disparou e, quando a conversa fica 1 hora sem
// mensagens (ou logo após o devedor pedir SAIR), grava a conversa no "Histórico interno"
// do processo do devedor no Konfiansa (tipo AUTOMÁTICO). Tudo passa pelo registro de prova
// ESF_KonfiansaHistory: pendente -> gravado (processo#histórico) | sem_processo | erro (com
// nova tentativa). Nunca grava duas vezes o mesmo texto no mesmo processo.
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;

use crate::db::{Database, KonfiansaHistoryRow, WaMessageRow};

/// Conversa parada por este tempo vai para o Konfiansa.
pub const SILENCE_SECS: i64 = 3600;
/// Depois do SAIR, espera só a confirmação sair.
pub const OPT_OUT_GRACE_SECS: i64 = 120;
const POLL_SECS: u64 = 60;
/// Tipo de histórico "AUTOMÁTICO" no Konfiansa.
pub(crate) const HISTORICO_TIPO: i32 = 41;
/// Tipos do histórico externo, por resultado (os mesmos que a equipe usa).
pub const TIPO_SEM_INTERESSE: i32 = 85;
pub const TIPO_EM_COBRANCA: i32 = 99;
pub const TIPO_CONTATO_EFETIVO: i32 = 100;
const BRIDGE_SOURCE: &str = include_str!("konfiansa_bridge.cs");

// ------------------------------------------------------------------
// Regras (puras, testadas)
// ------------------------------------------------------------------

/// Número real da conversa: `remoteJidAlt` quando ela está por LID.
pub fn phone_of(jid: &str, alt: &str) -> Option<String> {
    let pick = if alt.ends_with("@s.whatsapp.net") { alt } else if jid.ends_with("@s.whatsapp.net") { jid } else { return None };
    let digits: String = pick.split('@').next().unwrap_or("").chars().filter(|c| c.is_ascii_digit()).collect();
    (digits.len() >= 10).then_some(digits)
}

/// Caractere que o DesHistorico (texto não unicode, página 1252) guarda sem virar "?".
pub fn cabe_no_konfiansa(c: char) -> bool {
    let n = c as u32;
    (0x20..=0x7E).contains(&n) || c == '\t' || (0xA0..=0xFF).contains(&n)
        || "€‚ƒ„…†‡ˆ‰Š‹ŒŽ‘’“”•–—˜™š›œžŸ".contains(c)
}

/// O histórico do Konfiansa é texto não unicode: emoji e símbolos fora do Latin-1 não cabem.
pub fn sem_emoji(s: &str) -> String {
    // Pontuação tipográfica (comum em texto de IA) vira a equivalente simples, que o campo aceita.
    let s: String = s.chars().map(|c| match c {
        '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
        '\u{00A0}' | '\u{2007}' | '\u{202F}' | '\u{2009}' => ' ',
        '\u{201C}' | '\u{201D}' | '\u{201E}' => '"',
        '\u{2018}' | '\u{2019}' | '\u{201A}' => '\'',
        '\u{2026}' => '.',
        other => other,
    }).collect();
    // Só o que o campo (cp1252) guarda: qualquer outro caractere (⏰ U+23F0, marca invisível U+200E...)
    // viraria "?" no Konfiansa (backfill da campanha 22, 30/11).
    let limpo: String = s.chars().filter(|c| *c == '\n' || cabe_no_konfiansa(*c)).collect();
    limpo.lines().map(|l| l.trim_end()).collect::<Vec<_>>().join("\n")
}

pub fn fmt_phone(raw: &str) -> String {
    let d: String = raw.chars().filter(|c| c.is_ascii_digit()).collect();
    let d = if (d.len() == 12 || d.len() == 13) && d.starts_with("55") { d[2..].to_string() } else { d };
    // O WhatsApp guarda celular antigo sem o 9 (47 9683-4632): mostra como se disca (47) 99683-4632.
    let d = if d.len() == 10 && matches!(d.as_bytes()[2], b'6'..=b'9') { format!("{}9{}", &d[..2], &d[2..]) } else { d };
    match d.len() {
        11 => format!("({}) {}-{}", &d[..2], &d[2..7], &d[7..]),
        10 => format!("({}) {}-{}", &d[..2], &d[2..6], &d[6..]),
        _ => d,
    }
}

/// Texto do histórico, no formato da exportação de conversa do WhatsApp.
pub fn build_text(origem: &str, msgs: &[WaMessageRow]) -> String {
    let destino = msgs.first().map(|m| m.phone.as_str()).unwrap_or("");
    let devedor = msgs.iter().find(|m| !m.from_me && !m.push_name.trim().is_empty())
        .map(|m| sem_emoji(m.push_name.trim())).unwrap_or_else(|| "Devedor".into());
    let titulo = if origem.trim().is_empty() {
        format!("ENVIO REALESS para {} (devedor)", fmt_phone(destino))
    } else {
        format!("ENVIO REALESS de {} para {} (devedor)", fmt_phone(origem), fmt_phone(destino))
    };
    let mut linhas = vec![titulo, String::new()];
    for m in msgs {
        let quando = chrono::DateTime::from_timestamp(m.ts, 0).unwrap_or_default().with_timezone(&chrono::Local);
        let quem = if m.from_me { "REALESS".to_string() } else { devedor.clone() };
        linhas.push(format!("[{}] {}: {}", quando.format("%H:%M, %d/%m/%Y"), quem, sem_emoji(&m.text)));
    }
    linhas.join("\n")
}

/// Fatos do histórico externo (o credor vê) e o tipo dele. A IA redige o registro a partir
/// destes fatos. Recusa (pediu SAIR) -> SEM INTERESSE; devedor respondeu -> CONTATO EFETIVO,
/// direcionado ao negociador; sem resposta -> EM COBRANÇA.
pub fn build_external(origem: &str, motivo: &str, msgs: &[WaMessageRow]) -> (String, i32) {
    let destino = msgs.first().map(|m| m.phone.as_str()).unwrap_or("");
    let quando = msgs.first().map(|m| chrono::DateTime::from_timestamp(m.ts, 0).unwrap_or_default()
        .with_timezone(&chrono::Local).format("%d/%m/%Y").to_string()).unwrap_or_default();
    let respondeu = msgs.iter().any(|m| !m.from_me);
    // SAIR escrito na conversa também é recusa (o descadastro pode chegar depois ao Esfera).
    let pediu_sair = msgs.iter().any(|m| !m.from_me && {
        let t = m.text.trim().to_lowercase();
        t == "sair" || t.starts_with("sair ") || t.contains("descadastr") || t.contains("não quero receber")
    });
    let (resultado, tipo) = if motivo == "recusa" || pediu_sair {
        ("o devedor recusou prosseguir com a tratativa por este canal e pediu para não receber novas mensagens", TIPO_SEM_INTERESSE)
    } else if respondeu {
        ("o devedor respondeu e o atendimento foi direcionado ao negociador responsável para continuidade das tratativas", TIPO_CONTATO_EFETIVO)
    } else {
        ("o devedor não respondeu até o momento; aguardamos o retorno para dar continuidade ao atendimento", TIPO_EM_COBRANCA)
    };
    let origem = if origem.trim().is_empty() { String::new() } else { format!("número de origem {}; ", fmt_phone(origem)) };
    (format!("Canal WhatsApp; data do contato {}; {}telefone do devedor {}; finalidade: dar andamento à regularização do débito; resultado: {}.",
        quando, origem, fmt_phone(destino), resultado), tipo)
}

/// Instrução para a IA escrever o histórico externo (vai como instrução da empresa).
const EXTERNO_PROMPT: &str = "O texto recebido NÃO é mensagem para o cliente: é uma lista de fatos de um contato de \
cobrança, às vezes seguida da conversa pelo WhatsApp. Redija o registro para o histórico do processo, lido pelo credor, \
como um escritório de cobrança: bem formal e bem escrito, primeira pessoa do plural (ex.: entramos em contato, \
esclarecemos, encaminhamos), um único parágrafo de duas a quatro frases, sem saudação, sem emoji, sem nomes de pessoas \
e sem a palavra fatos. Conte o que de fato aconteceu neste caso: o que o devedor disse, pediu ou perguntou e o que foi \
esclarecido ou encaminhado (ex.: 'Na data de hoje, entramos em contato com o devedor por meio do WhatsApp ..., \
esclarecemos que o débito se refere a ... e o devedor solicitou ...'); isso é só um exemplo do tom, não um modelo: \
adapte ao caso. Inclua exatamente a data, os números de telefone, o canal WhatsApp e o resultado. O contato é por \
mensagem: nunca diga ligação, chamada, telefonema nem ligando. Não acrescente fatos, valores, prazos ou promessas. Não mencione robô, IA, automação nem sistema automático, nem taxa de emissão; não fale de valores em dinheiro. Se o devedor não respondeu, registre só o envio da mensagem e que aguardamos o retorno.";

/// Resposta da IA serve para o histórico externo? Mantém data, telefones e o resultado.
pub fn external_ok(base: &str, tipo: i32, texto: &str) -> bool {
    let t = texto.to_lowercase();
    let numeros_da_base: Vec<&str> = base.split(|c: char| !(c.is_ascii_digit() || matches!(c, '(' | ')' | '-' | '/' | ' ')))
        .map(str::trim).filter(|x| x.chars().filter(|c| c.is_ascii_digit()).count() >= 8).collect();
    let so_digitos = |x: &str| x.chars().filter(|c| c.is_ascii_digit()).collect::<String>();
    let texto_digitos = so_digitos(texto);
    let dados_ok = numeros_da_base.iter().all(|n| texto_digitos.contains(&so_digitos(n)));
    let resultado_ok = match tipo {
        TIPO_SEM_INTERESSE => t.contains("recus") || t.contains("não deseja") || t.contains("sem interesse"),
        TIPO_CONTATO_EFETIVO => t.contains("negociador"),
        _ => t.contains("retorno") || t.contains("resposta"),
    };
    let sem_rotulo = !t.contains("fatos") && !t.contains("resultado:") && !t.contains("finalidade:");
    // Dono (19/11): a IA escreveu "chamada telefônica"/"ligando" num contato que foi por mensagem.
    let sem_ligacao = !["chamada", "ligação", "ligações", "ligando", "ligamos", "telefonema"].iter().any(|p| t.contains(p));
    // Mesmas proibições do externo do PAFIXA (robô, IA, automação, taxa de emissão, valores).
    dados_ok && resultado_ok && sem_rotulo && sem_ligacao && !t.contains("r$") && texto.chars().count() <= 1200
        && history_text_problem(texto).is_none()
}

/// Escreve o histórico externo com IA, um provedor depois do outro até um acertar.
async fn external_by_ai(db: &Arc<Database>, campaign_id: i32, base: &str, tipo: i32, conversa: &str) -> Result<String, String> {
    external_by_ai_with(db, campaign_id, base, conversa, EXTERNO_PROMPT, |t| external_ok(base, tipo, t)).await
}

/// Como `external_by_ai`, com o prompt e a conferência dados (o disparo tem os seus).
async fn external_by_ai_with(db: &Arc<Database>, campaign_id: i32, base: &str, conversa: &str, prompt: &'static str,
                             ok: impl Fn(&str) -> bool) -> Result<String, String> {
    // A IA lê os fatos e a conversa (dono, 19/11: o externo conta o que aconteceu); a conferência usa só os fatos.
    let entrada = if conversa.trim().is_empty() { base.to_string() } else { format!("{}\n\nConversa pelo WhatsApp:\n{}", base, conversa) };
    let db2 = db.clone();
    let mut chain = tokio::task::spawn_blocking(move || {
        let company = db2.get_campaign_company_id(campaign_id).unwrap_or(1);
        let mut cfg = db2.get_ai_config(company).or_else(|| db2.get_ai_config(1)).ok_or("IA não configurada")?;
        cfg.system_prompt = prompt.to_string();
        Ok::<_, String>(crate::dispatcher::build_ai_fallback_chain(&db2, company, &cfg))
    }).await.map_err(|e| e.to_string())??;
    // Dono (30/11, "use o codex"): no histórico externo a Luna (Codex) vem primeiro dentro da fila da VPS.
    for cfg in chain.iter_mut().filter(|c| c.provider.eq_ignore_ascii_case("fila_vps")) {
        cfg.model = crate::ai_engine::AiEngine::fila_vps_luna_primeiro(&cfg.model);
    }
    let mut erros = Vec::new();
    for cfg in &chain {
        match crate::ai_engine::AiEngine::generate_message_chain(std::slice::from_ref(cfg), &entrada, "").await {
            Ok(texto) => {
                let texto = sem_emoji(texto.split_whitespace().collect::<Vec<_>>().join(" ").trim());
                if ok(&texto) { return Ok(texto); }
                erros.push(format!("{}: texto fora do padrão", cfg.provider));
            }
            Err(e) => erros.push(e),
        }
    }
    Err(format!("Nenhuma IA escreveu o histórico externo: {}", erros.join(" | ")))
}

/// Conversa para a IA do externo: "Nós:"/"Devedor:", sem emoji, as últimas 40 mensagens.
pub fn conversa_para_ia(msgs: &[WaMessageRow]) -> String {
    let inicio = msgs.len().saturating_sub(40);
    msgs[inicio..].iter().filter(|m| !m.text.trim().is_empty())
        .map(|m| format!("{}: {}", if m.from_me { "Nós" } else { "Devedor" }, sem_emoji(m.text.trim()).replace('\n', " ")))
        .collect::<Vec<_>>().join("\n")
}

/// Hora de fechar a conversa? "recusa" logo após o SAIR; "silencio" após 1 hora parada.
pub fn closing_reason(now: i64, last_ts: i64, opted_out: bool) -> Option<&'static str> {
    let idle = now - last_ts;
    if opted_out && idle >= OPT_OUT_GRACE_SECS { Some("recusa") } else if idle >= SILENCE_SECS { Some("silencio") } else { None }
}

// ------------------------------------------------------------------
// Histórico do próprio disparo (dono, 30/11: TODO disparo com histórico)
// ------------------------------------------------------------------
//
// A conversa só chegava pela Evolution (números 1722/4632). Disparo feito pelos aparelhos e chips
// do Esfera nunca aparece lá, então nunca fechava conversa nem virava histórico (campanha 22:
// 251 envios, 3 históricos). Agora a conversa do disparo é montada no próprio Esfera: a mensagem
// enviada (ESF_Contact) + as respostas que o aparelho capturou (ESF_ReplyInbound) SÓ daquele
// contato, no mesmo aparelho e no mesmo WhatsApp que enviou. Formato do dono (30/11):
// INTERNO = cópia da conversa (como a da Evolution), sem censura de nomes e números;
// EXTERNO = resumo escrito pela IA a partir da conversa (sem resposta = resumo do envio),
// conferido antes de gravar. Fecha como a da Evolution: 1 h parada ou logo após o SAIR.
// Um por (telefone, campanha). Telefone de 2+ devedores: interno (a conversa) em cada processo
// e externo neutro, de modelo fixo.

/// Motivo do histórico de um envio do disparo.
pub const MOTIVO_DISPARO: &str = "disparo";
/// Limite do externo (o interno é a conversa inteira).
pub const HISTORY_MAX_CHARS: usize = 1500;
/// Limite do interno (conversa).
pub const INTERNO_MAX_CHARS: usize = 30000;

/// Fatos do externo do disparo e o tipo. Só o que está no registro (dono, 30/11: o exemplo 1 dizia
/// "encaminhado ao negociador", o que não aconteceu): o envio, se o devedor respondeu, a recusa.
pub fn build_dispatch_external(origem: &str, motivo: &str, msgs: &[WaMessageRow]) -> (String, i32) {
    let destino = msgs.first().map(|m| m.phone.as_str()).unwrap_or("");
    let quando = msgs.first().map(|m| chrono::DateTime::from_timestamp(m.ts, 0).unwrap_or_default()
        .with_timezone(&chrono::Local).format("%d/%m/%Y").to_string()).unwrap_or_default();
    let respondeu = msgs.iter().any(|m| !m.from_me);
    let pediu_sair = msgs.iter().any(|m| !m.from_me && {
        let t = m.text.trim().to_lowercase();
        t == "sair" || t.starts_with("sair ") || t.contains("descadastr") || t.contains("não quero receber")
    });
    let (resultado, tipo) = if motivo == "recusa" || pediu_sair {
        ("o devedor pediu para não receber novas mensagens por este canal", TIPO_SEM_INTERESSE)
    } else if respondeu {
        ("o devedor respondeu à mensagem; o que ele escreveu está na conversa abaixo", TIPO_CONTATO_EFETIVO)
    } else {
        ("o devedor não respondeu até o momento; aguardamos o retorno", TIPO_EM_COBRANCA)
    };
    let origem = if origem.trim().is_empty() { String::new() } else { format!("número de origem {}; ", fmt_phone(origem)) };
    (format!("Canal WhatsApp; data do envio {}; {}telefone do devedor {}; mensagem enviada para dar andamento à regularização do débito; {}.",
        quando, origem, fmt_phone(destino), resultado), tipo)
}

/// Instrução da IA do externo do disparo: só fatos do registro, nada de repasse, acordo ou pagamento inventado.
const DISPARO_PROMPT: &str = "O texto recebido NÃO é mensagem para o cliente: são os dados de um envio de cobrança pelo \
WhatsApp, às vezes seguidos da conversa. Redija o registro para o histórico do processo, lido pelo credor: formal, primeira \
pessoa do plural (enviamos, aguardamos), um único parágrafo de duas a quatro frases, sem saudação, sem emoji e sem nomes de \
pessoas. Descreva SOMENTE o que está no registro: a data, o canal WhatsApp, os números de telefone, o envio da mensagem, o que o \
devedor respondeu (resuma, sem copiar) e o que enviamos depois, se houver. É PROIBIDO afirmar encaminhamento, repasse ou \
direcionamento a negociador ou equipe, acordo, proposta, parcelamento, desconto, boleto ou pagamento que não estejam escritos na \
conversa. Se o devedor não respondeu, diga só que enviamos a mensagem e aguardamos o retorno. Nunca diga ligação, chamada, \
telefonema nem ligando. Não mencione robô, IA, automação nem sistema automático, nem taxa de emissão; sem valores em dinheiro.";

/// Afirmações que o externo do disparo só pode fazer se o registro (conversa) também tiver.
const AFIRMACOES_DO_REGISTRO: [(&str, &[&str]); 3] = [
    ("repasse a negociador", &["negociador", "encaminh", "direcion", "repass", "transferi", "equipe responsável", "setor responsável"]),
    ("acordo ou proposta", &["acordo", "proposta", "parcel", "desconto", "renegocia"]),
    ("pagamento", &["pagamento", "pagou", "pago", "pagar", "paguei", "quita", "comprovante", "boleto", "pix"]),
];

/// Externo do disparo serve? Data, telefones e resultado dos fatos; nada afirmado fora do registro;
/// mesmas proibições do PAFIXA. `registro` = a conversa que a IA leu.
pub fn dispatch_external_ok(base: &str, tipo: i32, registro: &str, texto: &str) -> bool {
    dispatch_external_problem(base, tipo, registro, texto).is_none()
}

/// O que está errado no externo do disparo (None = serve).
pub fn dispatch_external_problem(base: &str, tipo: i32, registro: &str, texto: &str) -> Option<String> {
    if let Some(p) = history_text_problem(texto) { return Some(p); }
    let t = texto.to_lowercase();
    let r = registro.to_lowercase();
    for (nome, raizes) in AFIRMACOES_DO_REGISTRO {
        if let Some(raiz) = raizes.iter().find(|x| t.contains(**x)) {
            if !raizes.iter().any(|x| r.contains(*x)) { return Some(format!("afirma {} ('{}') fora do registro", nome, raiz)); }
        }
    }
    let so_digitos = |x: &str| x.chars().filter(|c| c.is_ascii_digit()).collect::<String>();
    let numeros: Vec<&str> = base.split(|c: char| !(c.is_ascii_digit() || matches!(c, '(' | ')' | '-' | '/' | ' ')))
        .map(str::trim).filter(|x| x.chars().filter(|c| c.is_ascii_digit()).count() >= 8).collect();
    let dig = so_digitos(texto);
    if let Some(n) = numeros.iter().find(|n| !dig.contains(&so_digitos(n))) { return Some(format!("faltou {}", n)); }
    if !t.contains("whatsapp") { return Some("faltou o canal WhatsApp".into()); }
    let resultado_ok = match tipo {
        TIPO_SEM_INTERESSE => ["recus", "não deseja", "sem interesse", "não receber", "deixar de receber", "descadastr"].iter().any(|x| t.contains(x)),
        TIPO_CONTATO_EFETIVO => ["respond", "retorn", "informou", "perguntou", "solicitou", "questionou", "escreveu", "manifest", "enviou"].iter().any(|x| t.contains(x)),
        _ => ["aguard", "não respondeu", "sem resposta", "sem retorno"].iter().any(|x| t.contains(x)),
    };
    if !resultado_ok { return Some("faltou o resultado (respondeu, não respondeu ou recusou)".into()); }
    if t.contains("fatos") || t.contains("resultado:") || t.contains("finalidade:") { return Some("rótulo dos dados no texto".into()); }
    if ["chamada", "ligação", "ligações", "ligando", "ligamos", "telefonema"].iter().any(|p| t.contains(p)) { return Some("fala de ligação".into()); }
    if !t.split(|c: char| !c.is_alphanumeric()).any(|w| w.ends_with("mos")) { return Some("sem primeira pessoa do plural".into()); }
    None
}

/// Resposta capturada no aparelho: (EventId, unix, chave do telefone, texto, tipo text|media).
pub type ReplyRow = (String, i64, String, String, String);

/// Conversa do disparo: a mensagem enviada e as respostas SÓ deste contato (lição do item 104:
/// nunca mensagem de outro número). Resposta de outro telefone ou de antes do envio fica de fora.
#[allow(clippy::too_many_arguments)]
pub fn dispatch_conversation(contact_id: i64, campaign_id: i32, phone: &str, nome: &str, sent_ts: i64, mensagem: &str,
                             origem: &str, respostas: &[ReplyRow]) -> Vec<WaMessageRow> {
    dispatch_conversation_com_audio(contact_id, campaign_id, phone, nome, sent_ts, mensagem, origem, respostas, &HashMap::new())
}

/// Como `dispatch_conversation`; nota de voz já transcrita sai "Áudio (m:ss): <transcrição>".
#[allow(clippy::too_many_arguments)]
pub fn dispatch_conversation_com_audio(contact_id: i64, campaign_id: i32, phone: &str, nome: &str, sent_ts: i64, mensagem: &str,
                                       origem: &str, respostas: &[ReplyRow], transcricoes: &HashMap<String, String>) -> Vec<WaMessageRow> {
    let key = Database::opt_out_key(phone);
    let mut out = vec![WaMessageRow {
        msg_id: format!("disparo:{}", contact_id), ts: sent_ts, phone_key: key.clone(), phone: phone.to_string(), from_me: true,
        push_name: String::new(), text: mensagem.to_string(), campaign_id, owner: origem.to_string(),
    }];
    let mut vistos = std::collections::HashSet::new();
    let mut respostas: Vec<&ReplyRow> = respostas.iter()
        .filter(|(id, ts, fone, _, _)| Database::opt_out_key(fone) == key && *ts >= sent_ts - 60 && vistos.insert(id.clone()))
        .collect();
    respostas.sort_by_key(|r| (r.1, r.0.clone()));
    for (id, ts, _, texto, tipo) in respostas {
        let texto = if texto.trim().is_empty() && tipo == "media" { "[mídia]".to_string() } else { texto.clone() };
        if texto.trim().is_empty() { continue; }
        let texto = match (voice_note_duration(&texto), transcricoes.get(id)) {
            (Some(d), Some(t)) if !t.trim().is_empty() => audio_line(&d, t),
            _ => texto,
        };
        out.push(WaMessageRow {
            msg_id: id.clone(), ts: *ts, phone_key: key.clone(), phone: phone.to_string(), from_me: false,
            push_name: nome.trim().to_string(), text: texto, campaign_id, owner: origem.to_string(),
        });
    }
    out
}

// ------------------------------------------------------------------
// Áudio no histórico (dono, 30/11): "todo áudio deve acompanhar o histórico original"
// ------------------------------------------------------------------
//
// O aparelho só captura o rótulo da nota de voz ("🎤 Mensagem de voz (0:49)"). No interno ela sai
// "Áudio (0:49): <transcrição>", com o mesmo transcritor da Marcela (serviço midia: Groq
// whisper-large-v3, depois whisper-large-v3-turbo). Conversa com nota de voz ainda sem transcrição
// ESPERA: o histórico não nasce nem é gravado até todas estarem transcritas.

/// Duração ("0:49") se o texto capturado é o rótulo de uma nota de voz.
pub fn voice_note_duration(texto: &str) -> Option<String> {
    let t = texto.to_lowercase();
    let i = t.find("mensagem de voz")?;
    let resto = &t[i..];
    let abre = resto.find('(')?;
    let fecha = resto[abre..].find(')')? + abre;
    let dur = resto[abre + 1..fecha].trim();
    let ok = dur.split(':').count() >= 2 && dur.split(':').all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()));
    ok.then(|| dur.to_string())
}

/// Linha da nota de voz no interno.
pub fn audio_line(duracao: &str, transcricao: &str) -> String {
    format!("Áudio ({}): {}", duracao, transcricao.split_whitespace().collect::<Vec<_>>().join(" "))
}

/// Notas de voz deste contato (mesmas regras da conversa) ainda sem transcrição: (EventId, unix, duração).
pub fn audios_sem_transcricao(phone: &str, sent_ts: i64, respostas: &[ReplyRow],
                              transcricoes: &HashMap<String, String>) -> Vec<(String, i64, String)> {
    let key = Database::opt_out_key(phone);
    let mut vistos = std::collections::HashSet::new();
    respostas.iter()
        .filter(|(id, ts, fone, _, _)| Database::opt_out_key(fone) == key && *ts >= sent_ts - 60 && vistos.insert(id.clone()))
        .filter_map(|(id, ts, _, texto, _)| voice_note_duration(texto)
            .filter(|_| transcricoes.get(id).map(|t| t.trim().is_empty()).unwrap_or(true))
            .map(|d| (id.clone(), *ts, d)))
        .collect()
}

/// O interno ainda tem nota de voz sem transcrição? (trava na hora de gravar)
pub fn interno_tem_audio_sem_transcricao(interno: &str) -> bool {
    interno.lines().any(|l| voice_note_duration(l).is_some())
}

/// Arquivo da nota de voz recebida (lição do item 104: nunca o áudio de outro contato). `proprias` =
/// horários das notas de voz DESTE contato agrupadas perto da que se quer (nenhuma de outro contato no
/// meio, conferido antes); os arquivos recebidos nesse intervalo têm de ser exatamente tantos quantas
/// as notas, e casam pela ordem. `arquivos` = (mtime unix, caminho).
pub fn pick_voice_file(arquivos: &[(i64, String)], proprias: &[i64], este_ts: i64) -> Result<String, String> {
    const FOLGA: i64 = 120;
    let mut proprias: Vec<i64> = proprias.to_vec();
    proprias.sort();
    let idx = proprias.iter().position(|t| *t == este_ts).ok_or("nota de voz fora do grupo")?;
    let (ini, fim) = (proprias[0] - FOLGA, proprias[proprias.len() - 1] + FOLGA);
    let mut perto: Vec<&(i64, String)> = arquivos.iter()
        .filter(|(m, p)| *m >= ini && *m <= fim && p.ends_with(".opus") && !p.contains("/Sent/"))
        .collect();
    perto.sort();
    if perto.len() != proprias.len() {
        return Err(format!("{} arquivo(s) para {} nota(s) de voz no horário: não dá para provar qual é qual", perto.len(), proprias.len()));
    }
    Ok(perto[idx].1.clone())
}

/// Pastas das notas de voz no aparelho, por WhatsApp (pacote) e usuário Android (clone = 10). O WhatsApp
/// com várias contas guarda em ".../accounts/<conta>/Media/..." (aparelho 12, Android 14); "*" = qualquer conta.
pub fn voice_note_dirs(package: &str, user: i64) -> Vec<String> {
    let base = format!("/storage/emulated/{}", user.max(0));
    let (app, pasta, notas) = if package == "com.whatsapp.w4b" {
        ("com.whatsapp.w4b", "WhatsApp Business", "WhatsApp Business Voice Notes")
    } else {
        ("com.whatsapp", "WhatsApp", "WhatsApp Voice Notes")
    };
    vec![format!("{}/Android/media/{}/{}/Media/{}", base, app, pasta, notas),
         format!("{}/Android/media/{}/{}/accounts/*/Media/{}", base, app, pasta, notas),
         format!("{}/{}/Media/{}", base, pasta, notas)]
}

/// Pasta entre aspas para o shell, deixando o "*" de fora das aspas (para o shell expandir).
pub fn shell_dir(dir: &str) -> String {
    format!("'{}'", dir.replace('\'', "").replace('*', "'*'"))
}

/// Corpo multipart/form-data da transcrição (o reqwest daqui não tem o recurso multipart).
pub fn whisper_multipart(boundary: &str, modelo: &str, nome: &str, audio: &[u8]) -> Vec<u8> {
    let mut b = Vec::new();
    for (campo, valor) in [("model", modelo), ("language", "pt"), ("response_format", "json"), ("temperature", "0")] {
        b.extend_from_slice(format!("--{}\r\nContent-Disposition: form-data; name=\"{}\"\r\n\r\n{}\r\n", boundary, campo, valor).as_bytes());
    }
    b.extend_from_slice(format!("--{}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{}\"\r\nContent-Type: audio/ogg\r\n\r\n",
        boundary, nome).as_bytes());
    b.extend_from_slice(audio);
    b.extend_from_slice(format!("\r\n--{}--\r\n", boundary).as_bytes());
    b
}

/// Transcreve uma nota de voz recebida num aparelho do disparo (só leitura no aparelho: lista e lê o
/// arquivo pelo shell). Mesmo transcritor da Marcela: Groq whisper-large-v3, depois -turbo.
fn transcribe_device_voice(db: &Database, device_id: i64, package: &str, user: i64, phone_key: &str, recebido_ts: i64) -> Result<String, String> {
    const JANELA: i64 = 600;
    // Nota de voz de OUTRO contato no mesmo WhatsApp perto do horário: não dá para provar o arquivo.
    let vizinhas = db.voice_replies_near(device_id, package, user, recebido_ts, JANELA);
    if vizinhas.iter().any(|(k, _)| k != phone_key) {
        return Err("nota de voz de outro contato no mesmo WhatsApp perto do horário: transcrever pelo VERITAS ou à mão".into());
    }
    let proprias: Vec<i64> = vizinhas.iter().map(|(_, t)| *t).collect();
    let serial = db.device_serial(device_id).ok_or("aparelho sem endereço ADB")?;
    let dia = |d: i64| chrono::DateTime::from_timestamp(recebido_ts + d * 86_400, 0).unwrap_or_default()
        .with_timezone(&chrono::Local).format("%Y%m%d").to_string();
    let mut padroes = Vec::new();
    for dir in voice_note_dirs(package, user) {
        for d in [-1, 0, 1] {
            padroes.push(format!("{}/PTT-{}-*.opus {}/*/PTT-{}-*.opus", shell_dir(&dir), dia(d), shell_dir(&dir), dia(d)));
        }
    }
    let lista = crate::adb_manager::AdbManager::execute_shell(&serial,
        &format!("for f in {}; do [ -f \"$f\" ] && stat -c '%Y|%n' \"$f\"; done 2>/dev/null", padroes.join(" ")), 20)?;
    let arquivos: Vec<(i64, String)> = lista.lines()
        .filter_map(|l| { let (m, p) = l.trim().split_once('|')?; Some((m.parse().ok()?, p.to_string())) }).collect();
    let arquivo = pick_voice_file(&arquivos, &proprias, recebido_ts)?;
    let b64 = crate::adb_manager::AdbManager::execute_shell(&serial, &format!("base64 '{}' 2>/dev/null || toybox base64 '{}'", arquivo, arquivo), 60)?;
    use base64::Engine;
    let audio = base64::engine::general_purpose::STANDARD.decode(b64.split_whitespace().collect::<String>())
        .map_err(|_| "arquivo de áudio ilegível".to_string())?;
    if audio.len() < 200 { return Err("arquivo de áudio vazio".into()); }
    let (chave, _, _) = db.get_ai_provider_key(1, "groq").filter(|(k, _, _)| !k.trim().is_empty()).ok_or("sem chave do Groq para transcrever")?;
    let client = reqwest::blocking::Client::builder().timeout(Duration::from_secs(120)).build().map_err(|e| e.to_string())?;
    let mut erros = Vec::new();
    for modelo in ["whisper-large-v3", "whisper-large-v3-turbo"] {
        let boundary = format!("esfera{}", chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0));
        let corpo = whisper_multipart(&boundary, modelo, "nota.ogg", &audio);
        let resp = client.post("https://api.groq.com/openai/v1/audio/transcriptions")
            .bearer_auth(chave.trim())
            .header("Content-Type", format!("multipart/form-data; boundary={}", boundary))
            .body(corpo).send();
        match resp {
            Ok(r) if r.status().is_success() => {
                let texto = r.json::<Value>().ok().and_then(|v| v.get("text").and_then(Value::as_str).map(|s| s.trim().to_string())).unwrap_or_default();
                if !texto.is_empty() {
                    return Ok(texto);
                }
                erros.push(format!("{}: vazio", modelo));
            }
            Ok(r) => erros.push(format!("{}: HTTP {}", modelo, r.status())),
            Err(e) => erros.push(format!("{}: {}", modelo, e)),
        }
    }
    Err(format!("transcrição falhou ({})", erros.join(" | ")))
}

/// Externo neutro (telefone de mais de um devedor): só o envio, sem nada do que foi conversado.
pub fn neutral_external(enviado: chrono::NaiveDate, phone: &str) -> String {
    format!("Em {}, enviamos mensagem pelo WhatsApp ao telefone {}, para dar andamento à regularização do débito.",
        enviado.format("%d/%m/%Y"), fmt_phone(phone))
}

/// Problema que impede gravar o EXTERNO (None = pode gravar): vazio, "None", grande demais,
/// fora do Latin-1 ou palavra proibida (robô, bot, IA, automação, inteligência artificial,
/// taxa de emissão, valores).
pub fn history_text_problem(texto: &str) -> Option<String> {
    if texto.trim().is_empty() { return Some("texto vazio".into()); }
    if texto.split(|c: char| !c.is_alphanumeric()).any(|w| w == "None" || w == "null") { return Some("campo vazio (None/null)".into()); }
    if texto.chars().count() > HISTORY_MAX_CHARS { return Some(format!("texto com mais de {} caracteres", HISTORY_MAX_CHARS)); }
    if texto.chars().any(|c| c as u32 > 0xFF) { return Some("caractere fora do Latin-1 (emoji?)".into()); }
    let t = texto.to_lowercase();
    let palavras: Vec<&str> = t.split(|c: char| !c.is_alphanumeric()).collect();
    if palavras.iter().any(|w| matches!(*w, "robô" | "robo" | "robôs" | "robos" | "bot" | "chatbot") || w.starts_with("automa") || w.starts_with("automá")) {
        return Some("palavra proibida: robô/automação".into());
    }
    if texto.split(|c: char| !c.is_alphanumeric()).any(|w| w == "IA" || w == "AI" || w == "ia") || t.contains("i.a.")
        || t.contains("inteligência artificial") || t.contains("inteligencia artificial") {
        return Some("palavra proibida: IA".into());
    }
    if t.contains("taxa de emissão") || t.contains("taxa de emissao") { return Some("palavra proibida: taxa de emissão".into()); }
    if t.contains("r$") || palavras.iter().any(|w| matches!(*w, "reais" | "centavos")) { return Some("fala de valores".into()); }
    None
}

/// Envios que entram na rodada: telefone válido do devedor (nunca nosso), sem histórico da mesma
/// campanha e sem conversa da Evolution ainda aberta (ela grava a conversa). Um por (telefone, campanha).
pub fn dispatches_to_record(
    envios: &[crate::db::SentDispatch],
    ja_tem: &std::collections::HashSet<(String, i32)>,
    conversa_aberta: &std::collections::HashSet<String>,
    nossos: &std::collections::HashSet<String>,
) -> Vec<crate::db::SentDispatch> {
    let mut vistos = std::collections::HashSet::new();
    envios.iter().filter(|e| {
        let key = Database::opt_out_key(&e.phone);
        key.len() >= 10 && !nossos.contains(&key) && !conversa_aberta.contains(&key)
            && !ja_tem.contains(&(key.clone(), e.campaign_id)) && vistos.insert((key, e.campaign_id))
    }).cloned().collect()
}

/// Literal SQL só com ASCII (acentos viram NCHAR, quebras CHAR(13)+CHAR(10)): o texto passa
/// intacto pelo sp_sqlexec do Konfiansa. Recebe o texto já sem emoji.
pub fn sql_text(s: &str) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut buf = String::new();
    let flush = |buf: &mut String, parts: &mut Vec<String>| {
        if !buf.is_empty() { parts.push(format!("'{}'", buf.replace('\'', "''"))); buf.clear(); }
    };
    for ch in s.replace("\r\n", "\n").chars() {
        if ch == '\n' { flush(&mut buf, &mut parts); parts.push("CHAR(13)+CHAR(10)".into()); }
        else if (ch as u32) < 128 { buf.push(ch); }
        else { flush(&mut buf, &mut parts); parts.push(format!("NCHAR({})", ch as u32)); }
    }
    flush(&mut buf, &mut parts);
    if parts.is_empty() { "''".into() } else { parts.join("+") }
}

/// Processo de um devedor no Konfiansa (linha da consulta por telefone).
#[derive(Debug, Clone, PartialEq)]
pub struct Processo {
    pub processo: i64,
    pub devedor: i64,
    pub situacao: String,
}

/// Processo atual (maior código) de cada devedor com o telefone; grava nos não quitados. Se
/// todos estiverem quitados, só no mais recente. Cadastros antigos que dividem o número ficam de fora.
pub fn pick_processes(rows: &[Processo]) -> Vec<Processo> {
    let mut atual: HashMap<i64, Processo> = HashMap::new();
    for r in rows {
        let e = atual.entry(r.devedor).or_insert_with(|| r.clone());
        if r.processo > e.processo { *e = r.clone(); }
    }
    let mut atuais: Vec<Processo> = atual.into_values().collect();
    atuais.sort_by_key(|p| p.processo);
    let abertos: Vec<Processo> = atuais.iter().filter(|p| !p.situacao.eq_ignore_ascii_case("Quitado")).cloned().collect();
    if !abertos.is_empty() { abertos } else { atuais.last().cloned().into_iter().collect() }
}

/// Variações do número como o Konfiansa pode guardar: DDD + número, com e sem o nono dígito.
pub fn phone_variants(phone: &str) -> Vec<String> {
    let d: String = phone.chars().filter(|c| c.is_ascii_digit()).collect();
    let d = if (d.len() == 12 || d.len() == 13) && d.starts_with("55") { d[2..].to_string() } else { d };
    let mut v = vec![d.clone()];
    if d.len() == 11 && d.as_bytes()[2] == b'9' { v.push(format!("{}{}", &d[..2], &d[3..])); }
    if d.len() == 10 { v.push(format!("{}9{}", &d[..2], &d[2..])); }
    v
}

// ------------------------------------------------------------------
// Régua Ao Vivo (15d/30d): histórico imediato após o envio
// ------------------------------------------------------------------

/// Tipo "COBRANÇA EM ANDAMENTO" (mantém o processo em 48 EM COBRANÇA).
pub const TIPO_REGUA_COBRANCA: i32 = 63;
/// Situações de cobrança em que a régua grava o tipo 63; fora delas, 100 (contato efetivo).
pub const SITUACOES_COBRANCA: [i32; 5] = [1, 3, 9, 25, 48];

/// Tipo do histórico da régua pela situação do processo: 63 nas situações de cobrança, 100 fora
/// delas. Nunca 41 (AUTOMÁTICO), que muda a situação para 36 AÇÃO ESPECIAL.
pub fn cadence_history_type(situacao: i32) -> i32 {
    if SITUACOES_COBRANCA.contains(&situacao) { TIPO_REGUA_COBRANCA } else { TIPO_CONTATO_EFETIVO }
}

fn cadence_stage_label(stage: &str) -> Option<&'static str> {
    match stage {
        "15d" => Some("lembrete de fatura vencida"),
        "30d" => Some("Aviso de Negativação e Protesto"),
        _ => None,
    }
}

/// Textos interno e externo do envio da régua (padrão ENVIO REALESS, sem emoji), na data dada.
pub fn build_cadence_history_texts_on(dia: chrono::NaiveDate, stage: &str, phone: &str, titulos: &[String]) -> (String, String) {
    let rotulo = cadence_stage_label(stage).unwrap_or("aviso de cobrança");
    let data = dia.format("%d/%m/%Y").to_string();
    let fone = fmt_phone(phone);
    let lista = titulos.iter().map(|t| sem_emoji(t.trim())).filter(|t| !t.is_empty()).collect::<Vec<_>>();
    let mut interno = vec![format!("ENVIO REALESS - {} enviado por WhatsApp em {} para {} (devedor).", rotulo, data, fone)];
    if !lista.is_empty() {
        interno.push(String::new());
        interno.push("Títulos:".to_string());
        interno.extend(lista.iter().cloned());
    }
    let finalidade = if stage == "30d" {
        "notificação de negativação (SPC/Serasa) e protesto em cartório, com prazo de 48h para regularização"
    } else {
        "lembrete de fatura vencida, com pedido de envio do comprovante caso o débito já esteja regularizado"
    };
    let titulos_ext = if lista.is_empty() { String::new() } else { format!("; títulos: {}", lista.join("; ")) };
    let externo = format!("ENVIO REALESS. Canal WhatsApp; data do envio {}; telefone do devedor {}; finalidade: {}{}.", data, fone, finalidade, titulos_ext);
    (sem_emoji(&interno.join("\n")), sem_emoji(&externo))
}

/// Igual a `build_cadence_history_texts_on`, com a data de hoje.
pub fn build_cadence_history_texts(stage: &str, phone: &str, titulos: &[String]) -> (String, String) {
    build_cadence_history_texts_on(chrono::Local::now().date_naive(), stage, phone, titulos)
}

/// Gravações do envio da régua: (tipo, externo, texto) para o interno e o externo, no mesmo tipo.
/// Estágio desconhecido não grava nada.
pub fn cadence_history_plan_on(dia: chrono::NaiveDate, situacao: i32, stage: &str, phone: &str, titulos: &[String]) -> Vec<(i32, bool, String)> {
    if cadence_stage_label(stage).is_none() { return vec![]; }
    let tipo = cadence_history_type(situacao);
    let (interno, externo) = build_cadence_history_texts_on(dia, stage, phone, titulos);
    vec![(tipo, false, interno), (tipo, true, externo)]
}

/// Grava no processo, logo após o envio confirmado pela tela, o histórico interno e o externo da
/// régua (tipo 63 ou 100). Devolve "processo#interno+extN".
pub fn record_cadence_history(processo: i64, situacao: i32, stage: &str, phone: &str, titulos: &[String], usuario: &str) -> Result<String, String> {
    let plano = cadence_history_plan_on(chrono::Local::now().date_naive(), situacao, stage, phone, titulos);
    if plano.is_empty() { return Err(format!("Estágio da régua desconhecido: {}", stage)); }
    let usuario: String = usuario.trim().to_uppercase().chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')).collect();
    let usuario = if usuario.is_empty() { "AUTOMACAO".to_string() } else { usuario };
    let mut feito = format!("{}", processo);
    for (tipo, externo, texto) in plano {
        let n = insert_once(processo, tipo, externo, &sql_text(&texto), &usuario)?;
        feito.push_str(&if externo { format!("+ext{}", n) } else { format!("#{}", n) });
    }
    Ok(feito)
}

// ------------------------------------------------------------------
// Ponte com o Konfiansa (compilada na 1ª vez com o csc do .NET Framework)
// ------------------------------------------------------------------

pub(crate) fn bridge_dir() -> PathBuf {
    let base = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    base.join("esfera_v3").join("konfiansa")
}

pub(crate) fn ensure_bridge() -> Result<PathBuf, String> {
    let dir = bridge_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("pasta da ponte do Konfiansa: {}", e))?;
    let src = dir.join("KonfiansaBridge.cs");
    let exe = dir.join("KonfiansaBridge.exe");
    let current = std::fs::read_to_string(&src).unwrap_or_default();
    if current == BRIDGE_SOURCE && exe.exists() {
        return Ok(exe);
    }
    std::fs::write(&src, BRIDGE_SOURCE).map_err(|e| format!("fonte da ponte do Konfiansa: {}", e))?;
    let windir = std::env::var("WINDIR").unwrap_or_else(|_| r"C:\Windows".into());
    let csc = ["Framework64", "Framework"].iter()
        .map(|f| PathBuf::from(&windir).join("Microsoft.NET").join(f).join("v4.0.30319").join("csc.exe"))
        .find(|p| p.exists())
        .ok_or("Compilador do .NET Framework 4 (csc.exe) não encontrado.")?;
    let out = crate::adb_manager::create_cmd(&csc)
        .arg("-nologo").arg(format!("-out:{}", exe.display()))
        .args(["-r:System.ServiceModel.dll", "-r:Microsoft.CSharp.dll", "-r:System.Data.dll", "-r:System.Core.dll"])
        .arg(&src)
        .output().map_err(|e| format!("csc: {}", e))?;
    if !out.status.success() || !exe.exists() {
        let _ = std::fs::remove_file(&src);
        return Err(format!("Falha ao compilar a ponte do Konfiansa: {}", String::from_utf8_lossy(&out.stdout).trim()));
    }
    Ok(exe)
}

/// Roda uma consulta no Konfiansa e devolve as linhas.
pub fn konfiansa_query(sql: &str) -> Result<Vec<Value>, String> {
    let cfg = crate::config::load_config();
    if cfg.konfiansa_win_user.trim().is_empty() || cfg.konfiansa_win_pass.is_empty() || cfg.konfiansa_logon.trim().is_empty() {
        return Err("Credenciais do Konfiansa não configuradas (konfiansa_win_user, konfiansa_win_pass, konfiansa_logon).".into());
    }
    let exe = ensure_bridge()?;
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let file = bridge_dir().join(format!("q_{}_{}.sql", std::process::id(), SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
    std::fs::write(&file, sql).map_err(|e| format!("arquivo da consulta: {}", e))?;
    let out = crate::adb_manager::create_cmd(&exe)
        .arg("--query-file").arg(&file)
        .env("KONFIANSA_WIN_USER", cfg.konfiansa_win_user.trim())
        .env("KONFIANSA_WIN_PASS", &cfg.konfiansa_win_pass)
        .env("KONFIANSA_LOGON", cfg.konfiansa_logon.trim())
        .output();
    let _ = std::fs::remove_file(&file);
    let out = out.map_err(|e| format!("ponte do Konfiansa: {}", e))?;
    if !out.status.success() {
        return Err(format!("Konfiansa: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    serde_json::from_str::<Vec<Value>>(text.trim()).map_err(|_| format!("Resposta inválida do Konfiansa: {}", text.chars().take(200).collect::<String>()))
}

fn processes_for(phones: &[String], credor: Option<i32>) -> Result<Vec<(String, i32, Processo)>, String> {
    let nums: Vec<String> = phones.iter().flat_map(|p| phone_variants(p)).filter(|n| n.chars().all(|c| c.is_ascii_digit())).collect();
    if nums.is_empty() { return Ok(vec![]); }
    let lista = nums.iter().map(|n| format!("'{}'", n)).collect::<Vec<_>>().join(",");
    let filtro_credor = credor.map(|c| format!("p.CodCliente={} AND ", c)).unwrap_or_default();
    let rows = konfiansa_query(&format!(
        "SELECT ISNULL(t.NumTelefoneExporta, ISNULL(t.NumDDD,'')+ISNULL(t.NumTelefone,'')) AS Fone, p.CodCliente AS Credor, \
         p.CodDevedor AS Devedor, p.CodProcesso AS Processo, ISNULL(s.DesProcessoSituacao,'') AS Situacao \
         FROM ClienteTelefone t JOIN Processo p ON p.CodDevedor=t.CodCliente \
         LEFT JOIN ProcessoSituacao s ON s.CodProcessoSituacao=p.CodProcessoSituacao \
         WHERE {}(t.NumTelefoneExporta IN ({l}) OR ISNULL(t.NumDDD,'')+ISNULL(t.NumTelefone,'') IN ({l}))",
        filtro_credor, l = lista))?;
    Ok(rows.iter().filter_map(|r| Some((
        r.get("Fone")?.as_str().unwrap_or("").to_string(),
        r.get("Credor")?.as_i64()? as i32,
        Processo { processo: r.get("Processo")?.as_i64()?, devedor: r.get("Devedor")?.as_i64()?, situacao: r.get("Situacao")?.as_str().unwrap_or("").to_string() },
    ))).collect())
}

/// Credor da campanha no Konfiansa: o mais comum entre os processos dos contatos já enviados.
pub(crate) fn campaign_credor(db: &Database, campaign_id: i32) -> Result<i32, String> {
    let salvo = db.campaign_konfiansa_credor(campaign_id);
    if salvo > 0 { return Ok(salvo); }
    let phones = db.campaign_sent_phones(campaign_id, 30);
    let rows = processes_for(&phones, None)?;
    let mut por_credor: HashMap<i32, std::collections::HashSet<String>> = HashMap::new();
    for (fone, credor, _) in rows {
        por_credor.entry(credor).or_default().insert(Database::opt_out_key(&fone));
    }
    let achados: std::collections::HashSet<String> = por_credor.values().flatten().cloned().collect();
    let Some((credor, fones)) = por_credor.into_iter().max_by_key(|(_, f)| f.len()) else {
        return Err("Credor da campanha não identificado no Konfiansa (nenhum telefone enviado encontrado).".into());
    };
    if fones.len() < 3.min(achados.len()).max(1) || fones.len() * 2 < achados.len() {
        return Err("Credor da campanha não identificado no Konfiansa (telefones em credores diferentes).".into());
    }
    db.set_campaign_konfiansa_credor(campaign_id, credor)?;
    println!("[KONFIANSA] Campanha {} usa o credor {} ({} de {} telefones).", campaign_id, credor, fones.len(), achados.len());
    Ok(credor)
}

/// Grava um histórico no processo, uma vez só: o mesmo texto e tipo já gravados (tentativa anterior
/// que caiu no meio) só devolvem o número existente. Interno fica bloqueado; externo aparece ao credor.
pub(crate) fn insert_once(processo: i64, tipo: i32, externo: bool, texto: &str, usuario: &str) -> Result<i64, String> {
    let ext = if externo { 1 } else { 0 };
    let existente = konfiansa_query(&format!(
        "SELECT TOP 1 CodProcessoHistorico AS n FROM ProcessoHistorico WHERE CodProcesso={} AND CodProcessoHistoricoTipo={} AND HisExterno={} \
         AND CAST(DesHistorico AS varchar(max)) = CAST({} AS varchar(max))", processo, tipo, ext, texto))?;
    if let Some(n) = existente.first().and_then(|x| x.get("n")).and_then(Value::as_i64) { return Ok(n); }
    let log = format!("{} - {}", chrono::Local::now().format("%d/%m/%Y %H:%M:%S"), usuario);
    let r = konfiansa_query(&format!(
        "INSERT INTO ProcessoHistorico (CodProcesso, CodProcessoHistorico, CodProcessoHistoricoTipo, HisExterno, BloHistorico, \
         DtaHistorico, DesHistorico, UsuHistorico, LogAtualiza) \
         SELECT {p}, ISNULL(MAX(CodProcessoHistorico),0)+1, {t}, {ext}, {blo}, GETDATE(), {texto}, '{u}', '{log}' \
         FROM ProcessoHistorico WITH (UPDLOCK, HOLDLOCK) WHERE CodProcesso={p}; \
         SELECT TOP 1 CodProcessoHistorico AS n FROM ProcessoHistorico WHERE CodProcesso={p} ORDER BY CodProcessoHistorico DESC",
        p = processo, t = tipo, ext = ext, blo = 1 - ext, texto = texto, u = usuario, log = log))?;
    r.first().and_then(|x| x.get("n")).and_then(Value::as_i64)
        .ok_or_else(|| format!("Konfiansa não confirmou o histórico no processo {}.", processo))
}

/// Situação atual do processo (código), para escolher o tipo do histórico do disparo.
fn process_situation(processo: i64) -> Result<i32, String> {
    let r = konfiansa_query(&format!("SELECT CodProcessoSituacao AS s FROM Processo WHERE CodProcesso={}", processo))?;
    r.first().and_then(|x| x.get("s")).and_then(Value::as_i64).map(|s| s as i32)
        .ok_or_else(|| format!("Processo {} sem situação no Konfiansa.", processo))
}

/// Só letras e dígitos ASCII: compara o texto gravado com o aprovado sem depender da página de código.
pub fn texto_esqueleto(s: &str) -> String {
    s.chars().filter(|c| c.is_ascii_alphanumeric()).collect()
}

/// Lê o histórico recém-gravado e confere com o texto aprovado.
fn confer_history(processo: i64, numero: i64, aprovado: &str) -> Result<(), String> {
    let r = konfiansa_query(&format!(
        "SELECT CAST(DesHistorico AS varchar(max)) AS t FROM ProcessoHistorico WHERE CodProcesso={} AND CodProcessoHistorico={}", processo, numero))?;
    let gravado = r.first().and_then(|x| x.get("t")).and_then(Value::as_str).unwrap_or("");
    if texto_esqueleto(gravado) == texto_esqueleto(aprovado) { Ok(()) } else {
        Err(format!("Conferência falhou: o histórico {}#{} não bate com o texto aprovado.", processo, numero))
    }
}

/// Disjuntor do histórico do disparo: uma falha de validação ou de conferência para TODA a
/// gravação de disparo até o Esfera reabrir (o dono vê "bloqueado" no registro e no log).
static DISJUNTOR_DISPARO: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Grava o histórico de um envio do disparo: valida, grava o interno (a conversa, tipo 63 em
/// cobrança e 100 fora; nunca 41) e o externo (tipo do resultado: 85/99/100) e confere cada um.
/// Telefone de 2+ devedores: a conversa em cada processo e o externo neutro. Devolve (status, processos, erro).
fn write_dispatch_history(db: &Database, h: &KonfiansaHistoryRow) -> (String, String, String) {
    use std::sync::atomic::Ordering;
    if DISJUNTOR_DISPARO.load(Ordering::SeqCst) {
        return ("erro".into(), h.processos.clone(), "Disjuntor do histórico do disparo desligado: aguardando o dono.".into());
    }
    let bloquear = |motivo: String| {
        DISJUNTOR_DISPARO.store(true, Ordering::SeqCst);
        eprintln!("[KONFIANSA] DISJUNTOR: histórico do disparo parado. {}", motivo);
        ("bloqueado".to_string(), h.processos.clone(), motivo)
    };
    let key = Database::opt_out_key(&h.phone);
    if key.len() < 10 || db.team_phone_keys().contains(&key) {
        return bloquear(format!("Telefone {} não é de devedor (vazio ou número nosso).", fmt_phone(&h.phone)));
    }
    let interno = sem_emoji(&h.texto);
    if interno_tem_audio_sem_transcricao(&interno) {
        return ("erro".into(), h.processos.clone(), "Nota de voz sem transcrição: o histórico espera a transcrição.".into());
    }
    if interno.trim().is_empty() || interno.chars().count() > INTERNO_MAX_CHARS {
        return bloquear("Interno vazio ou grande demais.".into());
    }
    let digitos = |s: &str| s.chars().filter(|c| c.is_ascii_digit()).collect::<String>();
    let fone_txt = digitos(&fmt_phone(&h.phone));
    // Título da conversa: "ENVIO REALESS ... para <telefone deste devedor> (devedor)".
    if !digitos(interno.lines().next().unwrap_or("")).ends_with(&fone_txt) {
        return bloquear("Interno não é a conversa deste telefone.".into());
    }
    let credor = match campaign_credor(db, h.campaign_id) { Ok(c) => c, Err(e) => return ("erro".into(), h.processos.clone(), e) };
    let rows = match processes_for(&[h.phone.clone()], Some(credor)) { Ok(r) => r, Err(e) => return ("erro".into(), h.processos.clone(), e) };
    let alvo = pick_processes(&rows.into_iter().map(|(_, _, p)| p).collect::<Vec<_>>());
    if alvo.is_empty() {
        return ("sem_processo".into(), String::new(), format!("Telefone {} sem processo do credor {} no Konfiansa.", fmt_phone(&h.phone), credor));
    }
    let dia = chrono::DateTime::from_timestamp(h.first_ts, 0).unwrap_or_default().with_timezone(&chrono::Local).date_naive();
    let neutro = alvo.len() > 1;
    let externo = if neutro { neutral_external(dia, &h.phone) } else { sem_emoji(&h.texto_externo) };
    if let Some(p) = history_text_problem(&externo) { return bloquear(format!("Externo barrado: {}.", p)); }
    if !digitos(&externo).contains(&fone_txt) { return bloquear("Externo não cita o telefone do devedor deste envio.".into()); }
    let cfg = crate::config::load_config();
    let usuario: String = cfg.konfiansa_logon.trim().to_uppercase().chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')).collect();
    let usuario = if usuario.is_empty() { "AUTOMACAO".to_string() } else { usuario };
    let mut feitos: Vec<String> = Vec::new();
    for p in alvo {
        let tipo_interno = match process_situation(p.processo) { Ok(s) => cadence_history_type(s), Err(e) => return ("erro".into(), feitos.join(";"), e) };
        let tipo_externo = if neutro || h.tipo_externo <= 0 { tipo_interno } else { h.tipo_externo };
        let mut item = format!("{}", p.processo);
        for (externo_flag, tipo, texto) in [(false, tipo_interno, &interno), (true, tipo_externo, &externo)] {
            let n = match insert_once(p.processo, tipo, externo_flag, &sql_text(texto), &usuario) {
                Ok(n) => n,
                Err(e) => return ("erro".into(), feitos.join(";"), e),
            };
            if let Err(e) = confer_history(p.processo, n, texto) {
                feitos.push(format!("{}?{}", item, n));
                return bloquear(format!("{} Gravados até aqui: {}", e, feitos.join(";")));
            }
            item.push_str(&if externo_flag { format!("+ext{}", n) } else { format!("#{}", n) });
        }
        feitos.push(item);
    }
    ("gravado".into(), feitos.join(";"), String::new())
}

/// Fecha as conversas do disparo prontas (a partir de `konfiansa_disparo_desde`): interno = a
/// conversa, externo = resumo da IA (sem IA que acerte, tenta de novo no próximo minuto).
async fn enqueue_dispatch_histories(db: &Arc<Database>, now: i64) -> Result<usize, String> {
    let desde = crate::config::load_config().konfiansa_disparo_desde.trim().to_string();
    if desde.is_empty() { return Ok(0); }
    let envios = db.sent_dispatches_between(&desde, now - OPT_OUT_GRACE_SECS)?;
    if envios.is_empty() { return Ok(0); }
    let ja_tem = db.konfiansa_history_keys()?;
    let abertas: std::collections::HashSet<String> = db.open_wa_conversations()?.into_iter().map(|c| c.0).collect();
    let nossos = db.team_phone_keys();
    let mut n = 0;
    for e in dispatches_to_record(&envios, &ja_tem, &abertas, &nossos) {
        let key = Database::opt_out_key(&e.phone);
        let respostas = if e.device_id > 0 { db.device_replies(e.device_id, &e.package, e.user, &key, e.sent_ts - 60)? } else { Vec::new() };
        let ids: Vec<String> = respostas.iter().map(|r| r.0.clone()).collect();
        let mut transcricoes = db.audio_transcripts(&ids)?;
        let last = std::iter::once(e.sent_ts).chain(respostas.iter().filter(|r| Database::opt_out_key(&r.2) == key).map(|r| r.1)).max().unwrap_or(e.sent_ts);
        let opted = db.opted_out_since(&key, e.sent_ts - 300);
        let Some(motivo) = closing_reason(now, last, opted) else { continue };
        // Dono (30/11): todo áudio acompanha o histórico original; sem transcrição, o histórico espera.
        let faltam = audios_sem_transcricao(&e.phone, e.sent_ts, &respostas, &transcricoes);
        for (evento, ts, _) in faltam.iter().take(3) {
            let (db2, pkg, ev, chave) = (db.clone(), e.package.clone(), evento.clone(), key.clone());
            let (dev, user, ts) = (e.device_id, e.user, *ts);
            let r = tokio::task::spawn_blocking(move || {
                let texto = transcribe_device_voice(&db2, dev, &pkg, user, &chave, ts)?;
                db2.save_audio_transcript(&ev, &texto, "adb+groq:whisper-large-v3")?;
                Ok::<_, String>(texto)
            }).await.unwrap_or_else(|e| Err(e.to_string()));
            match r {
                Ok(t) => { transcricoes.insert(evento.clone(), t); }
                Err(err) => eprintln!("[KONFIANSA] disparo {}: áudio {} sem transcrição ({}); histórico espera.", fmt_phone(&e.phone), evento, err),
            }
        }
        if !audios_sem_transcricao(&e.phone, e.sent_ts, &respostas, &transcricoes).is_empty() { continue; }
        let conversa = dispatch_conversation_com_audio(e.contact_id, e.campaign_id, &e.phone, &e.name, e.sent_ts, &e.message, &e.origem, &respostas, &transcricoes);
        let (base, tipo) = build_dispatch_external(&e.origem, motivo, &conversa);
        let registro = conversa_para_ia(&conversa);
        let externo = match external_by_ai_with(db, e.campaign_id, &base, &registro, DISPARO_PROMPT,
                                                |t| dispatch_external_ok(&base, tipo, &registro, t)).await {
            Ok(t) => t,
            Err(err) => { eprintln!("[KONFIANSA] disparo {}: {}", fmt_phone(&e.phone), err); continue; }
        };
        let interno = build_text(&e.origem, &conversa);
        if let Some(id) = db.create_dispatch_history(&key, &e.phone, e.campaign_id, e.sent_ts, &interno, &externo, tipo)? {
            println!("[KONFIANSA] Disparo para {} (campanha {}, {}): histórico {} pendente.", fmt_phone(&e.phone), e.campaign_id, motivo, id);
            n += 1;
        }
    }
    Ok(n)
}

/// Grava os históricos (interno e externo) nos processos do devedor. Devolve (status, processos, erro).
fn write_history(db: &Database, h: &KonfiansaHistoryRow) -> (String, String, String) {
    if h.motivo == MOTIVO_DISPARO { return write_dispatch_history(db, h); }
    let credor = match campaign_credor(db, h.campaign_id) { Ok(c) => c, Err(e) => return ("erro".into(), h.processos.clone(), e) };
    let rows = match processes_for(&[h.phone.clone()], Some(credor)) { Ok(r) => r, Err(e) => return ("erro".into(), h.processos.clone(), e) };
    let alvo = pick_processes(&rows.into_iter().map(|(_, _, p)| p).collect::<Vec<_>>());
    if alvo.is_empty() {
        return ("sem_processo".into(), String::new(), format!("Telefone {} sem processo do credor {} no Konfiansa.", fmt_phone(&h.phone), credor));
    }
    let cfg = crate::config::load_config();
    // Tudo no usuário do operador no Konfiansa (o mesmo do login da ponte).
    let usuario: String = cfg.konfiansa_logon.trim().to_uppercase().chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')).collect();
    let usuario = if usuario.is_empty() { "AUTOMACAO".to_string() } else { usuario };
    let interno = sql_text(&sem_emoji(&h.texto));
    let externo = (!h.texto_externo.trim().is_empty() && h.tipo_externo > 0)
        .then(|| sql_text(&sem_emoji(&h.texto_externo)));
    let mut feitos: Vec<String> = Vec::new();
    for p in alvo {
        let n = match insert_once(p.processo, HISTORICO_TIPO, false, &interno, &usuario) {
            Ok(n) => n,
            Err(e) => return ("erro".into(), feitos.join(";"), e),
        };
        let mut item = format!("{}#{}", p.processo, n);
        if let Some(ext) = &externo {
            match insert_once(p.processo, h.tipo_externo, true, ext, &usuario) {
                Ok(e) => item.push_str(&format!("+ext{}", e)),
                Err(e) => return ("erro".into(), feitos.join(";"), e),
            }
        }
        feitos.push(item);
    }
    ("gravado".into(), feitos.join(";"), String::new())
}

// ------------------------------------------------------------------
// Serviço em segundo plano
// ------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HubMessage {
    id: String,
    ts: i64,
    jid: String,
    #[serde(default)]
    alt: String,
    from_me: bool,
    #[serde(default)]
    push_name: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    owner: String,
}

#[derive(Debug, Deserialize)]
struct HubPage {
    pages: u64,
    #[serde(default)]
    owner: String,
    messages: Vec<HubMessage>,
}

static ORIGEM: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

async fn fetch_messages(since: i64, until: i64) -> Result<Vec<HubMessage>, String> {
    let cfg = crate::config::load_config();
    if cfg.hub_token.trim().is_empty() { return Err("Token do hub não configurado.".into()); }
    let addr: std::net::SocketAddr = cfg.hub_address.trim().parse().map_err(|_| "Endereço do hub deve ser IP:porta.".to_string())?;
    let client = crate::hub_client::client_vps(Duration::from_secs(30))?;
    let mut out = Vec::new();
    let mut page = 1u64;
    loop {
        let url = format!("https://{}:8443/api/desktop/evolution/messages?since={}&until={}&page={}", addr.ip(), since, until, page);
        let resp = client.get(&url).bearer_auth(cfg.hub_token.trim()).send().await.map_err(|e| format!("hub: {}", e))?;
        if !resp.status().is_success() { return Err(format!("hub respondeu HTTP {}", resp.status())); }
        let body: HubPage = resp.json().await.map_err(|e| format!("resposta do hub: {}", e))?;
        if !body.owner.trim().is_empty() {
            if let Ok(mut o) = ORIGEM.lock() { *o = body.owner.trim().to_string(); }
        }
        out.extend(body.messages);
        if page >= body.pages || page >= 50 { break; }
        page += 1;
    }
    Ok(out)
}

/// Lê no hub as mensagens novas da Evolution e guarda as dos contatos disparados.
async fn sync_messages(db: &Arc<Database>, now: i64) -> Result<(), String> {
    let cursor = db.evo_cursor().unwrap_or(now - 600);
    // Sobreposição de 5 min: mensagem que chegou atrasada não se perde (a repetida é ignorada).
    let since = (cursor - 300).max(now - 6 * 86_400);
    let msgs = fetch_messages(since, now).await?;
    let dispatched = db.dispatched_contacts()?;
    let rows: Vec<WaMessageRow> = msgs.into_iter().filter_map(|m| {
        let phone = phone_of(&m.jid, &m.alt)?;
        let key = Database::opt_out_key(&phone);
        let c = dispatched.get(&key)?;
        // Só a conversa a partir do disparo (com folga para o relógio).
        (m.ts >= c.first_sent_ts - 300).then(|| WaMessageRow {
            msg_id: m.id, ts: m.ts, phone_key: key, phone, from_me: m.from_me,
            push_name: m.push_name, text: m.text, campaign_id: c.campaign_id, owner: m.owner,
        })
    }).collect();
    let novas = db.store_wa_messages(&rows)?;
    db.set_evo_cursor(now)?;
    if novas > 0 { println!("[KONFIANSA] {} mensagens novas de devedores disparados.", novas); }
    Ok(())
}

/// Uma rodada: lê as mensagens novas, fecha as conversas prontas e grava as pendentes.
async fn tick(db: &Arc<Database>) -> Result<(), String> {
    let now = chrono::Utc::now().timestamp();
    // Hub fora não para o resto: os envios dos aparelhos e as pendências seguem para o Konfiansa.
    // Só não fecha conversa (sem as mensagens novas, "1 hora parada" pode ser falso).
    let hub_ok = match sync_messages(db, now).await {
        Ok(()) => true,
        Err(e) => { eprintln!("[KONFIANSA] {}", e); false }
    };

    let origem = ORIGEM.lock().map(|o| o.clone()).unwrap_or_default();
    let conversas = if hub_ok { db.open_wa_conversations()? } else { Vec::new() };
    for (key, _, _, first, last, _) in conversas {
        let opted = db.opted_out_since(&key, first - 300);
        if let Some(motivo) = closing_reason(now, last, opted) {
            let conversa = db.open_wa_messages(&key)?;
            if conversa.is_empty() { continue; }
            let numero = conversation_origin(&conversa, &origem);
            let (base, tipo) = build_external(&numero, motivo, &conversa);
            // Resposta já encaminhada pelo "WhatsApp retorno": ele grava o externo; aqui só a conversa.
            let ja_no_retorno = tipo == TIPO_CONTATO_EFETIVO && crate::config::load_config().retorno_negociador_enabled
                && db.return_case_exists(&key);
            // O externo é sempre escrito por IA; se nenhuma responder, tenta de novo no próximo minuto.
            let (externo, tipo) = if ja_no_retorno { (String::new(), 0) } else {
                match external_by_ai(db, conversa[0].campaign_id, &base, tipo, &conversa_para_ia(&conversa)).await {
                    Ok(t) => (t, tipo),
                    Err(e) => { eprintln!("[KONFIANSA] {}: {}", fmt_phone(&key), e); continue; }
                }
            };
            let id = db.create_konfiansa_history_full(&conversa, motivo, &build_text(&numero, &conversa), &externo, tipo)?;
            println!("[KONFIANSA] Conversa de {} fechada ({}): histórico {} pendente.", fmt_phone(&key), motivo, id);
        }
    }

    // Envio pelos aparelhos (sem conversa na Evolution) também vira histórico.
    if let Err(e) = enqueue_dispatch_histories(db, now).await { eprintln!("[KONFIANSA] fila do disparo: {}", e); }

    for h in db.konfiansa_histories_due()? {
        let db2 = db.clone();
        let h2 = h.clone();
        let (status, processos, erro) = tokio::task::spawn_blocking(move || write_history(&db2, &h2)).await
            .unwrap_or_else(|e| ("erro".into(), h.processos.clone(), e.to_string()));
        db.finish_konfiansa_history(h.history_id, &status, &processos, &erro)?;
        println!("[KONFIANSA] Histórico {} ({}): {} {}{}", h.history_id, fmt_phone(&h.phone), status, processos, if erro.is_empty() { String::new() } else { format!(" — {}", erro) });
    }
    Ok(())
}

/// Número que fez o disparo desta conversa: o da última mensagem enviada por nós; sem ele,
/// o de qualquer mensagem da conversa; por fim, o número informado pelo hub.
pub fn conversation_origin(msgs: &[WaMessageRow], fallback: &str) -> String {
    let pick = |only_mine: bool| msgs.iter().rev()
        .find(|m| (!only_mine || m.from_me) && !m.owner.trim().is_empty())
        .map(|m| m.owner.trim().to_string());
    pick(true).or_else(|| pick(false)).unwrap_or_else(|| fallback.to_string())
}

/// Telefones disparados, só dígitos com 55, sem repetição e ordenados (a lista que o robô usa).
pub fn dispatched_phone_list<'a>(phones: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut out: Vec<String> = phones.filter_map(|p| {
        let d: String = p.chars().filter(|c| c.is_ascii_digit()).collect();
        let d = if (10..=11).contains(&d.len()) { format!("55{}", d) } else { d };
        ((12..=13).contains(&d.len()) && d.starts_with("55")).then_some(d)
    }).collect();
    out.sort();
    out.dedup();
    out
}

/// A impressão inclui a lista antiga, a seleção das campanhas e os vínculos; renova a cada minuto.
static DEVEDORES_PUBLICADOS: std::sync::Mutex<(u64, i64)> = std::sync::Mutex::new((0, 0));

/// Publica no hub a lista de quem o Esfera disparou. O robô da VPS só repassa à negociadora
/// respostas desses números: contato normal do celular de disparo nunca vai para ela.
async fn publish_dispatched(db: &Arc<Database>) {
    let db2 = db.clone();
    let Ok(Ok((snapshot, selection))) = tokio::task::spawn_blocking(move || {
        let mut snapshot = db2.veritas_dispatch_snapshot()?;
        let contacts = db2.dispatched_contacts()?;
        snapshot.telefones = dispatched_phone_list(contacts.values().map(|c| c.phone.as_str()));
        let selection: Vec<_> = snapshot.empresas.iter().flat_map(|id| db2.get_campaigns(*id))
            .map(|c| (c.company_id,c.id,c.return_number,c.device_ids,c.status)).collect();
        Ok::<_,String>((snapshot,selection))
    }).await else { return };
    let impressao = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        let Ok(bytes) = serde_json::to_vec(&(&snapshot.empresas,&snapshot.telefones,&snapshot.vinculos,&selection)) else { return };
        bytes.hash(&mut h);
        h.finish()
    };
    let agora = chrono::Utc::now().timestamp();
    if DEVEDORES_PUBLICADOS.lock().map(|s| s.0 == impressao && agora - s.1 < 60).unwrap_or(false) {
        return;
    }
    let cfg = crate::config::load_config();
    if cfg.hub_token.trim().is_empty() { return; }
    let Ok(addr) = cfg.hub_address.trim().parse::<std::net::SocketAddr>() else { return };
    let Ok(client) = crate::hub_client::client_vps(Duration::from_secs(30)) else { return };
    let url = format!("https://{}:8443/api/desktop/evolution/devedores", addr.ip());
    match client.post(&url).bearer_auth(cfg.hub_token.trim()).json(&snapshot).send().await {
        Ok(r) if r.status().is_success() => {
            if let Ok(mut s) = DEVEDORES_PUBLICADOS.lock() { *s = (impressao, agora); }
        }
        Ok(r) => {
            let status = r.status();
            let erro = r.json::<serde_json::Value>().await.ok()
                .and_then(|body| body.get("erro").and_then(|v| v.as_str()).map(|v| v.chars().take(200).collect::<String>()))
                .unwrap_or_default();
            eprintln!("[DEVEDORES] hub respondeu HTTP {} ao publicar a lista. Erro: {}", status, erro);
        }
        Err(_) => eprintln!("[DEVEDORES] Falha de comunicação ao publicar autorizações de retorno."),
    }
}

pub fn start(db: Arc<Database>) {
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_secs(20)).await;
        loop {
            // Vale mesmo com o histórico do Konfiansa desligado: o repasse à negociadora depende dela.
            publish_dispatched(&db).await;
            if crate::config::load_config().konfiansa_history_enabled {
                if let Err(e) = tick(&db).await {
                    eprintln!("[KONFIANSA] {}", e);
                }
            }
            tokio::time::sleep(Duration::from_secs(POLL_SECS)).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn m(ts: i64, from_me: bool, push: &str, text: &str) -> WaMessageRow {
        WaMessageRow { msg_id: ts.to_string(), ts, phone_key: "1191703561".into(), phone: "5511991703561".into(), from_me,
            push_name: push.into(), text: text.into(), campaign_id: 16, owner: String::new() }
    }

    #[test]
    fn externo_fatos_por_resultado() {
        let enviada = m(1793820390, true, "Realess", "Oi");
        let resposta = m(1793820478, false, "Mel", "Quem fala?");
        let (sem, t1) = build_external("554796834632", "silencio", &[enviada.clone()]);
        assert_eq!(t1, TIPO_EM_COBRANCA);
        assert!(sem.contains("número de origem (47) 99683-4632; telefone do devedor (11) 99170-3561"), "{}", sem);
        assert!(sem.contains("não respondeu"));
        let (ret, t2) = build_external("554796834632", "silencio", &[enviada.clone(), resposta.clone()]);
        assert_eq!(t2, TIPO_CONTATO_EFETIVO);
        assert!(ret.contains("negociador responsável") && !ret.contains("Marcela"));
        let (rec, t3) = build_external("554796834632", "recusa", &[enviada, resposta]);
        assert_eq!(t3, TIPO_SEM_INTERESSE);
        assert!(rec.contains("recusou") && !rec.contains("R$"));
        let (sair, t4) = build_external("554796834632", "silencio", &[m(1, true, "R", "Oi"), m(2, false, "D", "Sair")]);
        assert_eq!(t4, TIPO_SEM_INTERESSE, "{}", sair);
    }

    #[test]
    fn resposta_da_ia_mantem_dados_e_resultado() {
        let enviada = m(1793820390, true, "Realess", "Oi");
        let (base, tipo) = build_external("554796834632", "silencio", &[enviada.clone(), m(1793820478, false, "Mel", "ok")]);
        let data = base.split("data do contato ").nth(1).unwrap().split(';').next().unwrap();
        let boa = format!("Em {}, realizamos contato com o devedor via WhatsApp, do número (47) 99683-4632 para o telefone (11) 99170-3561. O devedor retornou e o atendimento foi direcionado ao negociador responsável.", data);
        assert!(external_ok(&base, tipo, &boa), "{}", boa);
        assert!(!external_ok(&base, tipo, &base), "os fatos crus não servem");
        assert!(!external_ok(&base, tipo, "Contato por WhatsApp; houve retorno e foi ao negociador."));
        assert!(!external_ok(&base, TIPO_SEM_INTERESSE, &boa));
        let ligacao = boa.replace("realizamos contato com o devedor via WhatsApp", "realizamos chamada telefônica ao devedor via WhatsApp");
        assert!(!external_ok(&base, tipo, &ligacao), "contato por mensagem não vira ligação (19/11)");
        let conversa = conversa_para_ia(&[enviada, m(1793820478, false, "Mel", "me manda o contrato\nassinado")]);
        assert_eq!(conversa, "Nós: Oi\nDevedor: me manda o contrato assinado");
    }

    #[test]
    fn titulo_usa_o_numero_que_fez_o_disparo() {
        let mut a = m(1, true, "Realess", "oi");
        a.owner = "5547996271722".into();
        let mut b = m(2, false, "Mel", "ok");
        b.owner = "5547996271722".into();
        assert_eq!(conversation_origin(&[a.clone(), b], "5547999254497"), "5547996271722");
        assert_eq!(conversation_origin(&[m(1, true, "R", "oi")], "5547996834632"), "5547996834632");
        let t = build_text(&conversation_origin(&[a.clone()], ""), &[a]);
        assert!(t.starts_with("ENVIO REALESS de (47) 99627-1722 para"), "{}", t);
        assert_eq!(fmt_phone("554796834632"), "(47) 99683-4632");
        assert_eq!(fmt_phone("554733054406"), "(47) 3305-4406");
    }

    #[test]
    fn lista_de_disparados_so_digitos_com_55_sem_repetir() {
        let l = dispatched_phone_list(["(47) 99627-1722", "5547996271722", "4733054406", "123", "lid:999"].into_iter());
        assert_eq!(l, vec!["554733054406".to_string(), "5547996271722".to_string()]);
    }

    #[test]
    fn pontuacao_da_ia_vira_simples() {
        assert_eq!(sem_emoji("(47)\u{a0}99683\u{2011}4632 \u{201c}ok\u{201d}"), "(47) 99683-4632 \"ok\"");
    }

    #[test]
    fn numero_real_da_conversa_por_lid() {
        assert_eq!(phone_of("171979701268517@lid", "5511991703561@s.whatsapp.net").as_deref(), Some("5511991703561"));
        assert_eq!(phone_of("5511991703561@s.whatsapp.net", "").as_deref(), Some("5511991703561"));
        assert_eq!(phone_of("171979701268517@lid", ""), None);
        assert_eq!(phone_of("120363@g.us", ""), None);
    }

    #[test]
    fn fecha_na_recusa_logo_e_no_silencio_de_uma_hora() {
        assert_eq!(closing_reason(1000, 900, true), None);
        assert_eq!(closing_reason(1000, 1000 - OPT_OUT_GRACE_SECS, true), Some("recusa"));
        assert_eq!(closing_reason(5000, 5000 - 3599, false), None);
        assert_eq!(closing_reason(5000, 5000 - SILENCE_SECS, false), Some("silencio"));
    }

    #[test]
    fn texto_no_formato_do_whatsapp_sem_emoji() {
        let msgs = [m(1793820390, true, "Realess", "Oi Rf Gravacoes LTDA, tudo certo? ✅"), m(1793820478, false, "Mel Silva", "Favor descadastrar 📲")];
        let t = build_text("5547999254497", &msgs);
        let linhas: Vec<&str> = t.lines().collect();
        assert_eq!(linhas[0], "ENVIO REALESS de (47) 99925-4497 para (11) 99170-3561 (devedor)");
        assert_eq!(linhas[1], "");
        assert!(linhas[2].starts_with('[') && linhas[2].ends_with("] REALESS: Oi Rf Gravacoes LTDA, tudo certo?"), "{}", linhas[2]);
        assert!(linhas[3].ends_with("] Mel Silva: Favor descadastrar"), "{}", linhas[3]);
        assert!(!t.chars().any(|c| c as u32 > 0xFFFF));
        // ⏰ (U+23F0) e a marca invisível U+200E também viravam "?" no Konfiansa; acento fica.
        assert_eq!(sem_emoji("Pago \u{23F0}amanhã\u{200E} às 10h"), "Pago amanhã às 10h");
        assert!(cabe_no_konfiansa('€') && cabe_no_konfiansa('ç') && !cabe_no_konfiansa('\u{23F0}'));
    }

    #[test]
    fn sql_so_ascii_com_acentos_e_quebras() {
        assert_eq!(sql_text("Olá 'x'\nfim"), "'Ol'+NCHAR(225)+' ''x'''+CHAR(13)+CHAR(10)+'fim'");
        assert!(sql_text(&sem_emoji("a 😀 b")).is_ascii());
    }

    #[test]
    fn processo_atual_nao_quitado_de_cada_devedor() {
        let p = |processo, devedor, s: &str| Processo { processo, devedor, situacao: s.into() };
        // Telefone em 3 cadastros: dois antigos quitados e o atual em cobrança.
        let r = pick_processes(&[p(2600038544, 1, "Quitado"), p(2600037387, 2, "Quitado"), p(2600064562, 3, "EM COBRANÇA"), p(2600037310, 3, "Quitado")]);
        assert_eq!(r.iter().map(|x| x.processo).collect::<Vec<_>>(), vec![2600064562]);
        // Tudo quitado: só o mais recente.
        let r = pick_processes(&[p(10, 1, "Quitado"), p(20, 2, "Quitado")]);
        assert_eq!(r.iter().map(|x| x.processo).collect::<Vec<_>>(), vec![20]);
        assert!(pick_processes(&[]).is_empty());
    }

    #[test]
    fn variacoes_do_numero_com_e_sem_nono_digito() {
        assert_eq!(phone_variants("+5511991703561"), vec!["11991703561", "1191703561"]);
        assert_eq!(phone_variants("1191703561"), vec!["1191703561", "11991703561"]);
    }
}

#[cfg(test)]
mod cadence_history_tests {
    use super::*;

    fn titulos() -> Vec<String> {
        vec!["DP - 1001 - 01/09/2026".to_string(), "DP - 1002 - 01/10/2026".to_string()]
    }

    fn palavras(s: &str) -> Vec<String> {
        s.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(|w| w.to_lowercase()).collect()
    }

    #[test]
    fn cadence_history_type_63_nas_situacoes_de_cobranca_e_100_fora_nunca_41() {
        for s in [1, 3, 9, 25, 48] {
            assert_eq!(cadence_history_type(s), 63, "situação {}", s);
        }
        for s in [0, 2, 5, 12, 36, 46, 99] {
            assert_eq!(cadence_history_type(s), 100, "situação {}", s);
        }
        for s in -5..200 {
            assert_ne!(cadence_history_type(s), HISTORICO_TIPO, "nunca o tipo 41 (AUTOMÁTICO)");
        }
    }

    #[test]
    fn cadence_history_texts_envio_realess_sem_robo_ia_nem_emoji() {
        let dia = chrono::NaiveDate::from_ymd_opt(2026, 11, 25).unwrap();
        for stage in ["15d", "30d"] {
            let (interno, externo) = build_cadence_history_texts_on(dia, stage, "5575988052539", &titulos());
            for t in [&interno, &externo] {
                assert!(t.contains("ENVIO REALESS"), "{}", t);
                let w = palavras(t);
                assert!(!w.iter().any(|x| x == "ia" || x.starts_with("rob")), "{}", t);
                assert_eq!(sem_emoji(t), *t, "sem emoji");
                assert!(!t.to_lowercase().contains("taxa"), "nunca fala de taxa");
                assert!(t.contains("(75) 98805-2539"));
                assert!(t.contains("25/11/2026"));
            }
        }
        let (interno, externo) = build_cadence_history_texts_on(dia, "30d", "5575988052539", &titulos());
        assert!(interno.contains("Aviso de Negativação e Protesto"));
        assert!(interno.contains("DP - 1001 - 01/09/2026") && interno.contains("DP - 1002 - 01/10/2026"));
        assert!(externo.contains("48h") && externo.contains("DP - 1002 - 01/10/2026"));
        let (interno15, _) = build_cadence_history_texts_on(dia, "15d", "5575988052539", &titulos());
        assert!(interno15.to_lowercase().contains("fatura vencida"));
    }

    #[test]
    fn plano_do_historico_da_regua_grava_interno_e_externo_no_mesmo_tipo() {
        let dia = chrono::NaiveDate::from_ymd_opt(2026, 11, 25).unwrap();
        let plano = cadence_history_plan_on(dia, 48, "30d", "5575988052539", &titulos());
        assert_eq!(plano.iter().map(|(tipo, externo, _)| (*tipo, *externo)).collect::<Vec<_>>(), vec![(63, false), (63, true)]);
        let fora = cadence_history_plan_on(dia, 12, "15d", "5575988052539", &titulos());
        assert!(fora.iter().all(|(tipo, _, _)| *tipo == 100));
        assert!(cadence_history_plan_on(dia, 48, "45d", "5575988052539", &titulos()).is_empty(), "estágio desconhecido não grava");
    }

    // ---- Histórico do disparo (campanha 22: 251 envios, só 3 históricos) ----

    fn resp(id: &str, ts: i64, fone: &str, texto: &str) -> ReplyRow {
        (id.into(), ts, fone.into(), texto.into(), "text".into())
    }

    #[test]
    fn conversa_do_disparo_so_com_mensagens_deste_contato() {
        let envio = 1_796_000_000;
        let respostas = vec![
            resp("b", envio + 120, "2199998811", "Quem fala?"),
            resp("x", envio + 130, "2199990000", "Mensagem de OUTRO devedor"),   // item 104: nunca entra
            resp("a", envio + 60, "2199998811", "Boa tarde"),
            resp("a", envio + 60, "2199998811", "Boa tarde"),                    // repetida
            resp("v", envio - 3600, "2199998811", "Conversa antiga"),            // antes do envio
            ("m".into(), envio + 200, "2199998811".into(), "".into(), "media".into()),
        ];
        let c = dispatch_conversation(9, 22, "+5521999998811", "Maria da Silva Lopes", envio, "Oi Maria, tudo bem?", "", &respostas);
        assert_eq!(c.iter().map(|m| (m.from_me, m.text.as_str())).collect::<Vec<_>>(),
            vec![(true, "Oi Maria, tudo bem?"), (false, "Boa tarde"), (false, "Quem fala?"), (false, "[mídia]")]);
        assert!(c.iter().all(|m| m.phone_key == "2199998811" && m.campaign_id == 22));
        // Interno = cópia da conversa, com nome e telefone completos (dono, 30/11: sem censura).
        let interno = build_text("", &c);
        assert!(interno.starts_with("ENVIO REALESS para (21) 99999-8811 (devedor)"), "{}", interno);
        assert!(interno.contains("Maria da Silva Lopes: Quem fala?") && interno.contains("REALESS: Oi Maria, tudo bem?"));
        assert!(!interno.contains("OUTRO devedor"));
        // Sem resposta: fatos do envio para a IA, tipo EM COBRANÇA.
        let so_envio = dispatch_conversation(9, 22, "+5521999998811", "Maria", envio, "Oi", "", &[]);
        let (fatos, tipo) = build_external("", "silencio", &so_envio);
        assert_eq!(tipo, TIPO_EM_COBRANCA);
        assert!(fatos.contains("(21) 99999-8811") && fatos.contains("não respondeu"));
        let (_, tipo_resp) = build_external("", "silencio", &c);
        assert_eq!(tipo_resp, TIPO_CONTATO_EFETIVO);
    }

    #[test]
    fn externo_neutro_para_telefone_de_mais_de_um_devedor() {
        let dia = chrono::NaiveDate::from_ymd_opt(2026, 11, 27).unwrap();
        let t = neutral_external(dia, "+5521999998811");
        assert_eq!(t, "Em 27/11/2026, enviamos mensagem pelo WhatsApp ao telefone (21) 99999-8811, para dar andamento à regularização do débito.");
        assert_eq!(history_text_problem(&t), None);
    }

    #[test]
    fn externo_com_palavra_proibida_vazio_ou_none_nao_grava() {
        let longo = "x".repeat(HISTORY_MAX_CHARS + 1);
        for ruim in ["", "   ", "Mensagem enviada pelo robô da Realess", "Atendimento feito por IA.", "resposta da inteligência artificial",
                     "cobramos a taxa de emissão do boleto", "telefone None", "envio automático", "débito de R$ 100,00",
                     "Contato feito \u{2705}", longo.as_str()] {
            assert!(history_text_problem(ruim).is_some(), "devia barrar: {:?}", ruim.chars().take(40).collect::<String>());
        }
        // "dia", "iniciativa" e "via" não são a palavra IA.
        assert_eq!(history_text_problem("Na data de hoje, via WhatsApp, por iniciativa do credor, dia 27."), None);
        // A conferência da resposta da IA usa as mesmas proibições.
        let (base, tipo) = build_external("", "silencio", &[super::tests::m(1_796_000_000, true, "R", "Oi")]);
        assert!(!external_ok(&base, tipo, "Enviamos pelo robô mensagem ao (47) 99683-4632; aguardamos o retorno."));
    }

    #[test]
    fn so_envio_de_devedor_sem_historico_nem_conversa_aberta_e_sem_repetir() {
        use std::collections::HashSet;
        let e = |id: i64, camp: i32, fone: &str| crate::db::SentDispatch {
            contact_id: id, campaign_id: camp, phone: fone.into(), sent_ts: 1000 + id, message: "Oi".into(), name: String::new(),
            device_id: 0, package: String::new(), user: 0, origem: String::new() };
        let envios = vec![
            e(1, 22, "+5521999990001"),  // bom
            e(2, 22, "+5547996271722"),  // número nosso (1722): nunca
            e(3, 22, "+5564999841866"),  // já gravado (um dos 3): não duplica
            e(4, 22, "+5521999990004"),  // conversa da Evolution aberta: ela grava
            e(5, 22, "+552199990001"),   // mesmo devedor do 1 sem o 9: não repete
            e(6, 23, "+5521999990001"),  // mesma pessoa em outra campanha: é outro disparo
            e(7, 22, "123"),             // telefone inválido
        ];
        let ja_tem: HashSet<(String, i32)> = [(Database::opt_out_key("+5564999841866"), 22)].into_iter().collect();
        let abertas: HashSet<String> = [Database::opt_out_key("+5521999990004")].into_iter().collect();
        let nossos: HashSet<String> = [Database::opt_out_key("5547996271722")].into_iter().collect();
        let fila = dispatches_to_record(&envios, &ja_tem, &abertas, &nossos);
        assert_eq!(fila.iter().map(|f| (f.phone.as_str(), f.campaign_id)).collect::<Vec<_>>(), vec![("+5521999990001", 22), ("+5521999990001", 23)]);
    }

    #[test]
    fn externo_do_disparo_so_com_fatos_do_registro_exemplo_1() {
        // Exemplo 1 do backfill (processo 2600062543): a IA disse "encaminhado ao negociador", o que não aconteceu.
        let envio = 1_795_723_320; // 26/11/2026 17:02 (Brasília)
        let respostas = vec![
            resp("a", envio + 900, "6282257210", "Ola"),
            resp("b", envio + 901, "6282257210", "Boa tarde"),
            resp("c", envio + 61_920, "6282257210", "Bom dia"),
            resp("d", envio + 61_921, "6282257210", "Me vê o débito em aberto com vocês por favor"),
        ];
        let c = dispatch_conversation(1, 22, "+5562982257210", "Cantina da Pizza", envio,
            "Oi Cantina da Pizza, tudo bem?\n\nTemos uma opção disponível para você hoje!\n\nAtenciosamente, Equipe REALESS. Para deixar de receber mensagens por este canal, responda SAIR.",
            "", &respostas);
        let (base, tipo) = build_dispatch_external("", "silencio", &c);
        assert_eq!(tipo, TIPO_CONTATO_EFETIVO);
        assert!(!base.contains("negociador") && !base.contains("direcionado"), "os fatos não afirmam repasse: {}", base);
        let registro = conversa_para_ia(&c);
        let errado = "Em 26/11/2026, entramos em contato com o devedor por meio do WhatsApp, telefone (62) 98225-7210, para dar \
            andamento à regularização do débito; o devedor respondeu e solicitou que vissem o débito em aberto, o que foi encaminhado \
            ao negociador responsável para continuidade das tratativas.";
        let p = dispatch_external_problem(&base, tipo, &registro, errado).expect("tem que barrar o repasse inventado");
        assert!(p.contains("repasse"), "{}", p);
        let certo = "Em 26/11/2026, enviamos mensagem pelo WhatsApp ao telefone (62) 98225-7210 para dar andamento à \
            regularização do débito. O devedor respondeu com cumprimentos e, em 27/11/2026, solicitou a relação do débito em aberto.";
        assert_eq!(dispatch_external_problem(&base, tipo, &registro, certo), None);
        // Acordo e pagamento também só se estiverem na conversa.
        assert!(dispatch_external_problem(&base, tipo, &registro, &certo.replace("solicitou a relação do débito em aberto", "fechou acordo")).is_some());
        assert!(dispatch_external_problem(&base, tipo, &registro, &certo.replace("solicitou a relação do débito em aberto", "informou o pagamento")).is_some());
        let pagou = dispatch_conversation(1, 22, "+5562982257210", "C", envio, "Oi", "", &[resp("p", envio + 60, "6282257210", "Já paguei ontem")]);
        let (base_p, tipo_p) = build_dispatch_external("", "silencio", &pagou);
        let reg_p = conversa_para_ia(&pagou);
        assert_eq!(dispatch_external_problem(&base_p, tipo_p, &reg_p,
            "Em 26/11/2026, enviamos mensagem pelo WhatsApp ao telefone (62) 98225-7210. O devedor respondeu informando que já efetuou o pagamento."), None);
        // Sem resposta: só o envio e que aguardamos.
        let so = dispatch_conversation(1, 22, "+5562982257210", "C", envio, "Oi", "", &[]);
        let (base_s, tipo_s) = build_dispatch_external("", "silencio", &so);
        assert_eq!(tipo_s, TIPO_EM_COBRANCA);
        assert_eq!(dispatch_external_problem(&base_s, tipo_s, &conversa_para_ia(&so),
            "Em 26/11/2026, enviamos mensagem pelo WhatsApp ao telefone (62) 98225-7210 para dar andamento à regularização do débito. Aguardamos o retorno do devedor."), None);
    }

    #[test]
    fn nota_de_voz_sai_transcrita_no_interno_e_sem_transcricao_espera() {
        assert_eq!(voice_note_duration("\u{1F3A4} Mensagem de voz (0:49)").as_deref(), Some("0:49"));
        assert_eq!(voice_note_duration("\u{1F3A4} Enviou uma mensagem de voz (1:05)").as_deref(), Some("1:05"));
        assert_eq!(voice_note_duration("Ligação de voz perdida"), None);
        assert_eq!(voice_note_duration("mensagem de voz"), None);
        let envio = 1_795_723_320;
        let respostas = vec![
            resp("t", envio + 60, "4184073126", "Boa tarde"),
            resp("a", envio + 120, "4184073126", "\u{1F3B5} Mensagem de voz (0:49)"),
            resp("x", envio + 130, "4199990000", "\u{1F3A4} Mensagem de voz (0:10)"), // outro contato: nunca entra
        ];
        let mut tr: HashMap<String, String> = HashMap::new();
        // Sem transcrição: a nota de voz falta e o interno fica travado.
        assert_eq!(audios_sem_transcricao("+5541984073126", envio, &respostas, &tr), vec![("a".to_string(), envio + 120, "0:49".to_string())]);
        let crua = build_text("", &dispatch_conversation_com_audio(1, 22, "+5541984073126", "Churrascaria", envio, "Oi", "", &respostas, &tr));
        assert!(interno_tem_audio_sem_transcricao(&crua));
        // Transcrita: "Áudio (0:49): <texto>", sem trava, e o áudio do outro contato não aparece.
        tr.insert("a".into(), "  Olha, como eu verifiquei\n aqui no sistema ".into());
        tr.insert("x".into(), "áudio de outro devedor".into());
        assert!(audios_sem_transcricao("+5541984073126", envio, &respostas, &tr).is_empty());
        let interno = build_text("", &dispatch_conversation_com_audio(1, 22, "+5541984073126", "Churrascaria", envio, "Oi", "", &respostas, &tr));
        assert!(interno.contains("] Churrascaria: Áudio (0:49): Olha, como eu verifiquei aqui no sistema"), "{}", interno);
        assert!(!interno_tem_audio_sem_transcricao(&interno));
        assert!(!interno.contains("outro devedor"));
    }

    #[test]
    fn arquivo_da_nota_de_voz_so_com_um_candidato_no_horario() {
        let ts = 1_795_800_000;
        let a = |m: i64, p: &str| (m, p.to_string());
        let dir = "/storage/emulated/0/WhatsApp/Media/WhatsApp Voice Notes/202648";
        assert_eq!(pick_voice_file(&[a(ts + 5, &format!("{}/PTT-20261127-WA0003.opus", dir)), a(ts - 3600, &format!("{}/PTT-20261127-WA0001.opus", dir))], &[ts], ts),
            Ok(format!("{}/PTT-20261127-WA0003.opus", dir)));
        assert!(pick_voice_file(&[a(ts + 5, "x/PTT-1.opus"), a(ts - 40, "x/PTT-2.opus")], &[ts], ts).is_err(), "dois arquivos, uma nota: não prova");
        assert!(pick_voice_file(&[a(ts + 5, "x/Sent/PTT-1.opus")], &[ts], ts).is_err(), "nota enviada por nós não é a do devedor");
        assert!(pick_voice_file(&[], &[ts], ts).is_err());
        // Duas notas seguidas do MESMO contato: dois arquivos, casam pela ordem.
        let duas = [a(ts + 52, "x/PTT-20261127-WA0008.opus"), a(ts + 1, "x/PTT-20261127-WA0007.opus")];
        assert_eq!(pick_voice_file(&duas, &[ts + 50, ts], ts).as_deref(), Ok("x/PTT-20261127-WA0007.opus"));
        assert_eq!(pick_voice_file(&duas, &[ts, ts + 50], ts + 50).as_deref(), Ok("x/PTT-20261127-WA0008.opus"));
        assert_eq!(voice_note_dirs("com.whatsapp.w4b", 10)[0],
            "/storage/emulated/10/Android/media/com.whatsapp.w4b/WhatsApp Business/Media/WhatsApp Business Voice Notes");
        assert_eq!(voice_note_dirs("com.whatsapp", 0)[1], "/storage/emulated/0/Android/media/com.whatsapp/WhatsApp/accounts/*/Media/WhatsApp Voice Notes");
        assert_eq!(shell_dir("/a/accounts/*/Media/WhatsApp Voice Notes"), "'/a/accounts/'*'/Media/WhatsApp Voice Notes'");
        let corpo = String::from_utf8_lossy(&whisper_multipart("B", "whisper-large-v3", "nota.ogg", b"OGGDATA")).to_string();
        assert!(corpo.contains("name=\"model\"\r\n\r\nwhisper-large-v3\r\n") && corpo.contains("name=\"language\"\r\n\r\npt\r\n"));
        assert!(corpo.contains("filename=\"nota.ogg\"") && corpo.contains("OGGDATA") && corpo.ends_with("--B--\r\n"));
    }

    #[test]
    fn conferencia_compara_so_o_esqueleto_ascii() {
        assert_eq!(texto_esqueleto("Em 27/11/2026, enviamos à regularização"), texto_esqueleto("Em 27/11/2026,\r\nenviamos  ? regulariza??o"));
        assert_ne!(texto_esqueleto("telefone (21) 99999-8811"), texto_esqueleto("telefone (21) 99999-8812"));
    }
}

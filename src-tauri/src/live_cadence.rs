// ============================================================
// Esfera v3 — Régua Ao Vivo 15d/30d da carteira da Marcela (live_cadence.rs)
// Tecnoponto (credor 598), cobradora Marcela (CodCobrador 151 no Konfiansa).
//
// Regras puras e testadas: estágio pela idade real do título mais antigo vencido em aberto
// (15–29 dias -> 15d; 30+ -> 30d, pulando o 15d), travas de pagamento/acordo, um processo por
// CNPJ a cada 7 dias, idempotência (processo, estágio, assinatura dos títulos), supressões da
// VPS (conversa ativa/arquivada/aguardando humano travam o CNPJ; opt-out só o telefone) e a
// carta de 30d com o bloco jurídico travado (a IA só pode mexer no fechamento).
// Tudo falha fechado: Konfiansa ou VPS sem resposta = nada sai.
// ============================================================

use std::collections::{HashMap, HashSet};

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Credor Tecnoponto no Konfiansa.
pub const MARCELA_CREDOR: i32 = 598;
/// Cobradora Marcela (Usuario.CodUsuario = Processo.CodCobrador), conferido no Konfiansa em 25/11/2026.
pub const MARCELA_COBRADOR: i32 = 151;
/// Situações de processo aceitas (1 Cadastro, 3 Acordo, 9 Quebra de Acordo, 25 Cobrança em andamento, 48 Em cobrança).
pub const SITUACOES_ACEITAS: [i32; 5] = [1, 3, 9, 25, 48];
/// Intervalo mínimo entre envios para processos diferentes do mesmo CNPJ.
pub const CNPJ_INTERVALO_DIAS: i64 = 7;
/// Janela de conversa recente consultada na VPS.
pub const JANELA_CONVERSA_DIAS: u32 = 7;
/// Item 106: boleto avulso de negociador protege o processo só até este número de dias depois de
/// emitido (`Boleto.DtaDocumento`); passando disso, só parcelamento vigente segura a régua.
pub const ACORDO_NEGOCIADOR_DIAS: i64 = 7;

/// Lembrete de fatura vencida (sem SAIR, sem valores).
pub const DEFAULT_TEMPLATE_15D: &str = "Gostaríamos de informar que sua fatura está VENCIDA. Aproveite para efetuar o pagamento agora mesmo.\n\
Após a quitação da pendencia e baixa dos valores, será liberado o sistema da TECNOPONTO.\n\
Caso o débito esteja regularizado, pedimos que nos envie o comprovante de pagamento para devidas baixas.";

/// Aviso de Negativação e Protesto (sem SAIR). O bloco do título até "desconsiderar." é travado.
pub const DEFAULT_TEMPLATE_30D: &str = "Aviso de Negativação e Protesto\n\n\
Prezado(a) [EMPRESA] - [CNPJ]\n\n\
Processo: [PROCESSO]\n\n\
Informamos que, diante da inércia quanto às notificações anteriores, será iniciado o processo de inclusão do seu nome nos cadastros restritivos de crédito (SPC/Serasa) e protesto em cartório referente aos seguintes títulos:\n\n\
[TITULOS]\n\n\
O prazo final para evitar as medidas será em até 48h do envio desta notificação. Após este prazo, as providências serão tomadas sem nova comunicação.\n\n\
Caso o débito já esteja quitado, por gentileza desconsiderar.\n\n\
Agradecemos sua compreensão.";

const TITULO_30D: &str = "Aviso de Negativação e Protesto";
const FIM_BLOCO_30D: &str = "Caso o débito já esteja quitado, por gentileza desconsiderar.";
/// Fechamentos pré-aprovados (variação determinística anti-ban). O 30d segue o modelo do dono em
/// 8 blocos separados por linha em branco: nada entra entre o título e o "Prezado(a)".
const FECHAMENTOS_30D: [&str; 4] = ["Agradecemos sua compreensão.", "Agradecemos a atenção.", "Contamos com sua compreensão.", "Desde já, agradecemos."];
/// Palavras que a IA nunca pode trazer no fechamento nem no 15d.
const PROIBIDAS_IA: [&str; 18] = [
    "taxa", "emissão", "emissao", "r$", "boleto", "pix", "http", "www", "wa.me", "whatsapp.com", ".com", "sair", "robô", "robo", "prazo", "protesto", "serasa", "cartório",
];

// ------------------------------------------------------------------
// Tipos
// ------------------------------------------------------------------

/// Título do processo no Konfiansa.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KonfiansaTitle {
    pub titulo: String,
    pub especie: String,
    pub vencimento: NaiveDate,
    /// Tem recebimento lançado (ProcessoRecebimentoTitulo).
    pub pago: bool,
    /// Encerrado no Konfiansa (DtaEncerrado/TipEncerrado): quitado aqui ou em outro processo.
    pub quitado_em_outro: bool,
}

/// Boleto/PIX/parcela de acordo do processo.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KonfiansaCharge {
    pub qtd_parcelas: i32,
    pub vencimento: NaiveDate,
    pub recebido: bool,
    pub cancelado: bool,
    /// Boleto da boletagem automática (`ProcessoProposta.TipPropostaAcordoBoletagem = 1`): não é
    /// acordo de pessoa e não protege o processo (Item 106).
    #[serde(default)]
    pub automatica: bool,
    /// Emissão do boleto (`Boleto.DtaDocumento`). Sem data = recente (falha fechada: protege).
    #[serde(default)]
    pub emitido: Option<NaiveDate>,
}

impl KonfiansaCharge {
    /// Cobrança viva que segura a régua (Item 106, regra do dono de 27/11/2026):
    /// parcelamento vigente protege sempre; boletagem automática nunca; boleto avulso de
    /// negociador só enquanto estiver no prazo e tiver até `ACORDO_NEGOCIADOR_DIAS` de emitido.
    pub fn protege(&self, today: NaiveDate) -> bool {
        if self.cancelado { return false; }
        if self.qtd_parcelas > 1 { return true; }
        if self.automatica || self.vencimento < today { return false; }
        match self.emitido {
            Some(e) => (today - e).num_days() <= ACORDO_NEGOCIADOR_DIAS,
            None => true,
        }
    }
}

/// Processo da carteira da Marcela com tudo o que a régua precisa decidir.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KonfiansaProcessCandidate {
    pub processo: i64,
    pub devedor: i64,
    pub situacao: i32,
    pub empresa: String,
    /// Só dígitos.
    pub cnpj: String,
    pub titulos: Vec<KonfiansaTitle>,
    pub cobrancas: Vec<KonfiansaCharge>,
    /// Celulares na ordem de preferência do cadastro (qualificados primeiro).
    pub telefones: Vec<String>,
}

/// Situação de um telefone na VPS.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct VpsPhoneFlags {
    #[serde(default)]
    pub optout: bool,
    #[serde(default)]
    pub arquivada: bool,
    #[serde(default)]
    pub conversa_ativa: bool,
    #[serde(default)]
    pub aguardando_humano: bool,
}

/// Resposta da VPS para um documento (CNPJ/CPF).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct VpsSuppressionResult {
    pub cnpj_suprimido: bool,
    #[serde(default)]
    pub motivos_cnpj: Vec<String>,
    #[serde(default)]
    pub telefones: HashMap<String, VpsPhoneFlags>,
}

/// Decisão da régua para um processo. `blocked = None` e `stage = Some` = pode enviar.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CadenceDecision {
    pub processo: i64,
    pub devedor: i64,
    pub situacao: i32,
    pub empresa: String,
    pub cnpj: String,
    pub stage: Option<String>,
    pub phone: Option<String>,
    pub titulos_lines: Vec<String>,
    pub signature: String,
    pub dias_atraso: i64,
    pub blocked: Option<String>,
}

// ------------------------------------------------------------------
// Elegibilidade
// ------------------------------------------------------------------

fn digits(s: &str) -> String {
    s.chars().filter(|c| c.is_ascii_digit()).collect()
}

/// Celular brasileiro no formato 55 + DDD + 9XXXXXXXX; fixo e lixo ficam de fora.
pub fn normalize_mobile(raw: &str) -> Option<String> {
    let d = digits(raw);
    let d = d.trim_start_matches('0').to_string();
    let local = if (d.len() == 12 || d.len() == 13) && d.starts_with("55") { d[2..].to_string() } else { d };
    let local = if local.len() == 10 && matches!(local.as_bytes()[2], b'6'..=b'9') { format!("{}9{}", &local[..2], &local[2..]) } else { local };
    (local.len() == 11 && local.as_bytes()[2] == b'9' && local[..2].bytes().all(|b| b != b'0')).then(|| format!("55{}", local))
}

/// Linha de `[TITULOS]`: `<ESPECIE> - <TITULO> - <DD/MM/AAAA>`.
pub fn title_line(t: &KonfiansaTitle) -> String {
    format!("{} - {} - {}", t.especie.trim(), t.titulo.trim(), t.vencimento.format("%d/%m/%Y"))
}

/// Assinatura dos títulos vencidos elegíveis (ordem não importa).
pub fn titles_signature(lines: &[String]) -> String {
    use sha2::{Digest, Sha256};
    let mut v: Vec<&str> = lines.iter().map(|s| s.trim()).collect();
    v.sort_unstable();
    hex::encode(Sha256::digest(v.join("\n").as_bytes()))[..16].to_string()
}

fn decision_base(c: &KonfiansaProcessCandidate) -> CadenceDecision {
    CadenceDecision {
        processo: c.processo,
        devedor: c.devedor,
        situacao: c.situacao,
        empresa: c.empresa.clone(),
        cnpj: digits(&c.cnpj),
        stage: None,
        phone: None,
        titulos_lines: vec![],
        signature: String::new(),
        dias_atraso: 0,
        blocked: None,
    }
}

fn block(mut d: CadenceDecision, motivo: &str) -> CadenceDecision {
    d.stage = None;
    d.phone = None;
    d.blocked = Some(motivo.to_string());
    d
}

fn evaluate_one(
    c: &KonfiansaProcessCandidate,
    today: NaiveDate,
    vps: &HashMap<String, VpsSuppressionResult>,
    local_optouts: &HashSet<String>,
    sent_signatures: &HashSet<(i64, String, String)>,
    max_atraso_30d: i64,
) -> CadenceDecision {
    let mut d = decision_base(c);
    if !SITUACOES_ACEITAS.contains(&c.situacao) {
        return block(d, "situacao_fora");
    }
    let abertos: Vec<&KonfiansaTitle> = c.titulos.iter().filter(|t| !t.pago && !t.quitado_em_outro).collect();
    let mut vencidos: Vec<&KonfiansaTitle> = abertos.iter().copied().filter(|t| t.vencimento < today).collect();
    if vencidos.is_empty() {
        return block(d, if abertos.is_empty() { "ja_pago" } else { "abaixo_15d" });
    }
    vencidos.sort_by(|a, b| (a.vencimento, a.titulo.as_str()).cmp(&(b.vencimento, b.titulo.as_str())));
    d.titulos_lines = vencidos.iter().map(|t| title_line(t)).collect();
    d.signature = titles_signature(&d.titulos_lines);
    d.dias_atraso = (today - vencidos[0].vencimento).num_days();
    // Pagamento recebido aguardando baixa; parcelamento vigente ou boleto recente de negociador
    // ainda no prazo (a boletagem automática não conta: Item 106).
    let vivas: Vec<&KonfiansaCharge> = c.cobrancas.iter().filter(|x| !x.cancelado).collect();
    if vivas.iter().any(|x| x.recebido) {
        return block(d, "ja_pago");
    }
    if vivas.iter().any(|x| x.protege(today)) {
        return block(d, "acordo_ativo");
    }
    let stage = match d.dias_atraso {
        n if n >= 30 && max_atraso_30d > 0 && n > max_atraso_30d => return block(d, "atraso_acima_do_limite"),
        n if n >= 30 => "30d",
        n if n >= 15 => "15d",
        _ => return block(d, "abaixo_15d"),
    };
    if sent_signatures.contains(&(c.processo, stage.to_string(), d.signature.clone())) {
        return block(d, "ja_enviado");
    }
    // Celulares válidos do cadastro (sem repetir).
    let mut celulares: Vec<String> = Vec::new();
    for t in &c.telefones {
        if let Some(m) = normalize_mobile(t) {
            if !celulares.contains(&m) { celulares.push(m); }
        }
    }
    if celulares.is_empty() {
        return block(d, "sem_telefone_valido");
    }
    // VPS: sem resposta para o documento = não envia.
    let Some(res) = vps.get(&d.cnpj) else { return block(d, "vps_sem_resposta"); };
    if res.cnpj_suprimido {
        let motivo = ["conversa_ativa", "aguardando_humano", "arquivada"].into_iter()
            .find(|m| res.motivos_cnpj.iter().any(|x| x == m)).unwrap_or("conversa_ativa");
        return block(d, motivo);
    }
    for (flag, motivo) in [
        (res.telefones.values().any(|f| f.conversa_ativa), "conversa_ativa"),
        (res.telefones.values().any(|f| f.aguardando_humano), "aguardando_humano"),
        (res.telefones.values().any(|f| f.arquivada), "arquivada"),
    ] {
        if flag { return block(d, motivo); }
    }
    let key = crate::db::Database::opt_out_key;
    let optout_vps = |tel: &str| res.telefones.iter().any(|(k, f)| f.optout && key(k) == key(tel));
    match celulares.into_iter().find(|tel| !local_optouts.contains(&key(tel)) && !optout_vps(tel)) {
        Some(tel) => {
            d.stage = Some(stage.to_string());
            d.phone = Some(tel);
            d
        }
        None => block(d, "optout_telefone"),
    }
}

/// Decide a régua para cada processo da carteira. `sent_signatures`: (processo, estágio,
/// assinatura) já enviados; `recent_cnpj_sends`: último envio da régua por CNPJ (dígitos);
/// `local_optouts`: chaves (`opt_out_key`) descartadas localmente (opt-out em qualquer empresa e
/// números sem WhatsApp); `max_atraso_30d`: acima desse atraso o aviso de 30 dias não sai (0 = sem
/// limite). No máximo 1 processo por CNPJ: 30d antes de 15d, o mais antigo antes.
pub fn evaluate_candidates(
    candidates: &[KonfiansaProcessCandidate],
    today: NaiveDate,
    vps: &HashMap<String, VpsSuppressionResult>,
    local_optouts: &HashSet<String>,
    sent_signatures: &HashSet<(i64, String, String)>,
    recent_cnpj_sends: &HashMap<String, NaiveDate>,
    max_atraso_30d: i64,
) -> Vec<CadenceDecision> {
    let mut out: Vec<CadenceDecision> = candidates.iter().map(|c| evaluate_one(c, today, vps, local_optouts, sent_signatures, max_atraso_30d)).collect();
    let mut por_cnpj: HashMap<String, Vec<usize>> = HashMap::new();
    for (i, d) in out.iter().enumerate() {
        if d.blocked.is_none() { por_cnpj.entry(d.cnpj.clone()).or_default().push(i); }
    }
    for (cnpj, mut idx) in por_cnpj {
        let recente = recent_cnpj_sends.get(&cnpj).map(|dt| (today - *dt).num_days() < CNPJ_INTERVALO_DIAS).unwrap_or(false);
        if recente {
            for i in idx { out[i] = block(out[i].clone(), "cnpj_intervalo"); }
            continue;
        }
        idx.sort_by_key(|&i| (out[i].stage.as_deref() != Some("30d"), -out[i].dias_atraso, out[i].processo));
        for &i in &idx[1..] { out[i] = block(out[i].clone(), "cnpj_outro_processo"); }
    }
    out
}

// ------------------------------------------------------------------
// Textos: 30d com bloco jurídico travado e 15d com os 3 fatos
// ------------------------------------------------------------------

fn normalize_text(s: &str) -> String {
    s.replace("\r\n", "\n").replace('\r', "\n").trim().to_string()
}

/// Bloco travado (do título até "desconsiderar.") do modelo padrão, com os marcadores.
fn locked_core_template() -> &'static str {
    let fim = DEFAULT_TEMPLATE_30D.find(FIM_BLOCO_30D).expect("bloco do 30d") + FIM_BLOCO_30D.len();
    &DEFAULT_TEMPLATE_30D[..fim]
}

/// O modelo de 30d mantém o bloco jurídico exato; depois dele só pode vir um fechamento curto.
pub fn locked_30d_template_ok(template: &str) -> bool {
    let t = normalize_text(template);
    let core = locked_core_template();
    let Some(rest) = t.strip_prefix(core) else { return false; };
    let rest = rest.trim();
    rest.is_empty() || (!rest.contains('\n') && valid_ai_fragment(rest))
}

/// Trecho curto livre (fechamento do 30d): uma linha, sem números, sem marcador, sem link e sem
/// nenhuma palavra que mexa no conteúdo jurídico ou fale de taxa/boleto/PIX.
pub fn valid_ai_fragment(s: &str) -> bool {
    let t = s.trim();
    let low = t.to_lowercase();
    !t.is_empty()
        && t.chars().count() <= 80
        && !t.contains('\n')
        && !t.chars().any(|c| c.is_ascii_digit() || matches!(c, '[' | ']' | '{' | '}' | '<' | '>' | '/' | '@'))
        && !PROIBIDAS_IA.iter().any(|p| low.contains(p))
        && !low.split(|c: char| !c.is_alphanumeric()).any(|w| w == "ia")
}

fn render_30d_core(empresa: &str, cnpj: &str, processo: i64, titulos_lines: &[String]) -> String {
    locked_core_template()
        .replace("[EMPRESA]", empresa.trim())
        .replace("[CNPJ]", cnpj.trim())
        .replace("[PROCESSO]", &processo.to_string())
        .replace("[TITULOS]", &titulos_lines.iter().map(|l| l.trim()).collect::<Vec<_>>().join("\n"))
}

fn check_30d_fields(empresa: &str, cnpj: &str, processo: i64, titulos_lines: &[String]) -> Result<(), String> {
    if empresa.trim().is_empty() { return Err("campo_vazio: EMPRESA".into()); }
    if digits(cnpj).is_empty() { return Err("campo_vazio: CNPJ".into()); }
    if processo <= 0 { return Err("campo_vazio: PROCESSO".into()); }
    if titulos_lines.is_empty() || titulos_lines.iter().any(|l| l.trim().is_empty() || l.contains('\n')) {
        return Err("campo_vazio: TITULOS".into());
    }
    Ok(())
}

/// Fechamento pré-aprovado de um item: o do modelo (se houver) ou um dos `FECHAMENTOS_30D`,
/// escolhido por `seed`. Também é a base que a IA varia.
pub fn approved_30d_closing(template: &str, seed: u64) -> String {
    let fechamento_modelo = if locked_30d_template_ok(template) {
        normalize_text(template)[locked_core_template().len()..].trim().to_string()
    } else {
        String::new()
    };
    let i = (seed % FECHAMENTOS_30D.len() as u64) as usize;
    if i == 0 && !fechamento_modelo.is_empty() { fechamento_modelo } else { FECHAMENTOS_30D[i].to_string() }
}

/// Monta o Aviso de Negativação e Protesto no layout do modelo do dono: 8 blocos separados por
/// linha em branco (título, "Prezado(a)", processo, aviso, títulos um por linha, prazo,
/// "desconsiderar" e fechamento). A IA só varia o fechamento; saída fora das regras é descartada
/// e entra o fechamento pré-aprovado escolhido por `seed`. O texto final passa por
/// `verify_30d_invariants` (erro = não envia).
pub fn build_locked_30d_message(
    template: &str,
    empresa: &str,
    cnpj: &str,
    processo: i64,
    titulos_lines: &[String],
    ai_closing: Option<&str>,
    seed: u64,
) -> Result<String, String> {
    if !locked_30d_template_ok(template) {
        return Err("O modelo de 30d precisa manter o bloco jurídico exato (do título até \"desconsiderar.\").".into());
    }
    check_30d_fields(empresa, cnpj, processo, titulos_lines)?;
    let fechamento = match ai_closing.map(str::trim) {
        Some(f) if valid_ai_fragment(f) => f.to_string(),
        _ => approved_30d_closing(template, seed),
    };
    let texto = format!("{}\n\n{}", render_30d_core(empresa, cnpj, processo, titulos_lines), fechamento);
    verify_30d_invariants(&texto, empresa, cnpj, processo, titulos_lines)?;
    Ok(texto)
}

/// Conferência final do 30d, caractere a caractere: o texto é exatamente o bloco jurídico (título,
/// empresa, CNPJ, processo, todos os títulos e o prazo de 48h, com as linhas em branco do modelo)
/// seguido de uma linha em branco e um fechamento curto de uma linha. Nada entre o título e o
/// "Prezado(a)"; nenhum marcador, link, valor ou menção a taxa.
pub fn verify_30d_invariants(final_text: &str, empresa: &str, cnpj: &str, processo: i64, titulos_lines: &[String]) -> Result<(), String> {
    check_30d_fields(empresa, cnpj, processo, titulos_lines)?;
    let texto = normalize_text(final_text);
    let core = render_30d_core(empresa, cnpj, processo, titulos_lines);
    if !texto.starts_with(TITULO_30D) { return Err("bloco_alterado: título".into()); }
    let Some(resto) = texto.strip_prefix(&core) else {
        return Err("bloco_alterado: conteúdo jurídico, dados do Konfiansa ou texto extra antes do Prezado(a)".into());
    };
    let Some(fechamento) = resto.strip_prefix("\n\n") else {
        return Err("bloco_alterado: fechamento fora do padrão".into());
    };
    if fechamento.trim() != fechamento || !valid_ai_fragment(fechamento) {
        return Err("bloco_alterado: fechamento fora do padrão".into());
    }
    let sobras = crate::body_vars::find_unresolved_markers(&texto);
    if !sobras.is_empty() {
        return Err(format!("campo_vazio: {}", sobras.join(", ")));
    }
    let low = texto.to_lowercase();
    if low.contains("taxa") || low.contains("r$") || crate::dispatcher::find_link(&texto).is_some() {
        return Err("bloco_alterado: valor, taxa ou link".into());
    }
    Ok(())
}

/// Resposta da IA para o 15d serve? Mantém os 3 fatos (vencida, sistema da TECNOPONTO liberado,
/// comprovante), sem números, valores, taxa, link, marcador nem SAIR.
pub fn valid_15d_variant(s: &str) -> bool {
    let t = normalize_text(s);
    let low = t.to_lowercase();
    !t.is_empty()
        && t.chars().count() <= 600
        && low.contains("vencid")
        && low.contains("tecnoponto")
        && low.contains("comprovante")
        && !t.chars().any(|c| c.is_ascii_digit() || matches!(c, '[' | ']' | '{' | '}' | '<' | '>' | '@'))
        && !["taxa", "emissão", "emissao", "r$", "boleto", "pix", "http", "www", "wa.me", ".com", "sair", "robô", "robo"].iter().any(|p| low.contains(p))
        && !low.split(|c: char| !c.is_alphanumeric()).any(|w| w == "ia")
}

/// Lembrete de 15d: o modelo com [EMPRESA]/[NOME] preenchidos pela razão social; a variação da
/// IA só substitui o modelo se passar em `valid_15d_variant`. Marcador sem valor = erro.
pub fn build_15d_message(template: &str, empresa: &str, ai_text: Option<&str>) -> Result<String, String> {
    let mut campos = HashMap::new();
    if !empresa.trim().is_empty() { campos.insert("empresa".to_string(), empresa.trim().to_string()); }
    let base = normalize_text(&crate::body_vars::render_contact_vars(template, empresa, &campos));
    let sobras = crate::body_vars::find_unresolved_markers(&base);
    if !sobras.is_empty() {
        return Err(format!("campo_vazio: {}", sobras.join(", ")));
    }
    if base.is_empty() {
        return Err("campo_vazio: modelo de 15d vazio".into());
    }
    Ok(match ai_text {
        Some(a) if valid_15d_variant(a) => normalize_text(a),
        _ => base,
    })
}

// ------------------------------------------------------------------
// Variação leve por IA (15d e 30d)
// A IA reescreve só o que pode variar: o fechamento do 30d (o bloco jurídico nunca vai para a
// IA e nada entra entre o título e o "Prezado(a)") e o lembrete do 15d (o modelo, sem os dados do devedor). Toda saída passa pelas
// travas determinísticas (`valid_ai_fragment`, `valid_15d_variant`, `verify_30d_invariants`);
// falha, demora ou quebra de regra = sai o texto pré-aprovado.
// ------------------------------------------------------------------

/// Variação de um item. `None` = sai o fechamento/texto pré-aprovado.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CadenceAiVariation {
    pub closing: Option<String>,
    pub text_15d: Option<String>,
}

impl CadenceAiVariation {
    pub fn is_empty(&self) -> bool {
        self.closing.is_none() && self.text_15d.is_none()
    }
}

/// Tempo máximo de cada pedido à cadeia de IA.
const IA_TIMEOUT_SECS: u64 = 120;
/// Instrução da régua (subordinada às regras fixas do motor de IA).
const IA_PROMPT_REGUA: &str = "Variação leve: troque poucas palavras e mantenha o mesmo sentido, o mesmo tom formal e o mesmo tamanho aproximado. \
Não cite taxa, taxa de emissão, valores, boleto, PIX, links, números nem a palavra SAIR. Não acrescente prazos, datas, consequências, saudação ou despedida que não estejam no texto.";

/// Limpa a resposta da IA para o fechamento: tira aspas e espaços repetidos. `None` se não
/// passar em `valid_ai_fragment`.
pub fn clean_ai_fragment(raw: &str) -> Option<String> {
    let t = raw.trim().trim_matches(|c| matches!(c, '"' | '\'' | '“' | '”' | '*')).trim();
    let t = t.split_whitespace().collect::<Vec<_>>().join(" ");
    valid_ai_fragment(&t).then_some(t)
}

/// Variação do 15d: a IA recebe o modelo (sem dados do devedor). Marcadores do modelo precisam
/// voltar intactos; depois de preenchidos, o texto passa em `valid_15d_variant`.
pub fn render_15d_ai(template: &str, empresa: &str, raw: &str) -> Option<String> {
    let modelo = normalize_text(template);
    if crate::body_vars::find_unresolved_markers(&modelo).iter().any(|m| !raw.contains(m.as_str())) {
        return None;
    }
    let mut campos = HashMap::new();
    if !empresa.trim().is_empty() { campos.insert("empresa".to_string(), empresa.trim().to_string()); }
    let texto = normalize_text(&crate::body_vars::render_contact_vars(raw, empresa, &campos));
    (crate::body_vars::find_unresolved_markers(&texto).is_empty() && valid_15d_variant(&texto)).then_some(texto)
}

/// Texto final com a variação da IA. Se a variação não fechar as travas, cai no pré-aprovado.
pub fn message_for_with_ai(cfg: &LiveCadenceConfig, d: &CadenceDecision, ai: &CadenceAiVariation) -> Result<String, String> {
    let com_ia = match d.stage.as_deref() {
        Some("30d") => build_locked_30d_message(&cfg.template_30d, &d.empresa, &fmt_document(&d.cnpj), d.processo, &d.titulos_lines, ai.closing.as_deref(), d.processo as u64),
        Some("15d") => build_15d_message(&cfg.template_15d, &d.empresa, ai.text_15d.as_deref()),
        _ => return Err("estágio inválido".into()),
    };
    match com_ia {
        Ok(t) => Ok(t),
        Err(_) if !ai.is_empty() => message_for(cfg, d),
        Err(e) => Err(e),
    }
}

/// Cadeia de IA da empresa (a mesma das campanhas), com a instrução da régua.
pub fn cadence_ai_chain(db: &Database, company_id: i32) -> Vec<crate::db::AiConfig> {
    let config = db.get_ai_config(company_id).unwrap_or_else(|| crate::db::AiConfig {
        company_id,
        provider: "groq".to_string(),
        model: "openai/gpt-oss-120b".to_string(),
        temperature: 0.7,
        system_prompt: String::new(),
        api_key: String::new(),
        endpoint: String::new(),
    });
    let mut chain = crate::dispatcher::build_ai_fallback_chain(db, company_id, &config);
    for c in chain.iter_mut() { c.system_prompt = IA_PROMPT_REGUA.to_string(); }
    chain
}

/// Pede a variação à IA. Qualquer falha vira `None` no campo (fallback pré-aprovado).
pub async fn generate_ai_variation(chain: &[crate::db::AiConfig], cfg: &LiveCadenceConfig, d: &CadenceDecision) -> CadenceAiVariation {
    if chain.is_empty() { return CadenceAiVariation::default(); }
    let pedir = |base: String| async move {
        match tokio::time::timeout(std::time::Duration::from_secs(IA_TIMEOUT_SECS), crate::ai_engine::AiEngine::generate_message_chain(chain, &base, "")).await {
            Ok(Ok(t)) => Some(t),
            _ => None,
        }
    };
    match d.stage.as_deref() {
        Some("30d") => {
            let fechamento = approved_30d_closing(&cfg.template_30d, d.processo as u64);
            CadenceAiVariation {
                closing: pedir(fechamento).await.and_then(|t| clean_ai_fragment(&t)),
                text_15d: None,
            }
        }
        Some("15d") => CadenceAiVariation {
            text_15d: pedir(normalize_text(&cfg.template_15d)).await.and_then(|t| render_15d_ai(&cfg.template_15d, &d.empresa, &t)),
            ..Default::default()
        },
        _ => CadenceAiVariation::default(),
    }
}

/// Teste sintético de 30d no número pessoal do dono (sem processo no Konfiansa): dados fictícios,
/// mesmo render + variação por IA + bolha única. Nunca grava item da fila nem histórico no Konfiansa.
pub const TESTE_SINTETICO_FONE: &str = "5575988052539";

pub fn synthetic_30d_decision() -> CadenceDecision {
    CadenceDecision {
        processo: 123,
        devedor: 0,
        situacao: 25,
        empresa: "EMPRESA TESTE LTDA".into(),
        cnpj: "00000000000100".into(),
        stage: Some("30d".into()),
        phone: Some(TESTE_SINTETICO_FONE.into()),
        titulos_lines: vec!["DP - 1001 - 01/09/2026".into(), "DP - 1002 - 01/10/2026".into()],
        signature: "teste-sintetico".into(),
        dias_atraso: 85,
        blocked: None,
    }
}

/// Carta sintética de 30d (com IA quando houver) já conferida pelas invariantes. Devolve o texto
/// e se a IA entrou (fechamento).
pub async fn synthetic_30d_message(db: std::sync::Arc<Database>) -> Result<(String, bool), String> {
    let cfg = db.live_cadence_config();
    let d = synthetic_30d_decision();
    let db2 = db.clone();
    let company = cfg.company_id;
    let chain = tokio::task::spawn_blocking(move || cadence_ai_chain(&db2, company)).await.map_err(|e| e.to_string())?;
    let ai = generate_ai_variation(&chain, &cfg, &d).await;
    let texto = message_for_with_ai(&cfg, &d, &ai)?;
    verify_30d_invariants(&texto, &d.empresa, &fmt_document(&d.cnpj), d.processo, &d.titulos_lines)?;
    Ok((texto, !ai.is_empty()))
}

/// Envia a carta sintética só para o número de teste do dono, pelo primeiro celular autorizado
/// da régua. Sem item na fila e sem histórico no Konfiansa.
pub async fn send_synthetic_30d(db: std::sync::Arc<Database>) -> Result<String, String> {
    let (texto, _) = synthetic_30d_message(db.clone()).await?;
    let cfg = db.live_cadence_config();
    let (db_pick, cfg_pick) = (db.clone(), cfg.clone());
    let (choice, devices) = tokio::task::spawn_blocking(move || pick_device_for(&db_pick, &cfg_pick, TESTE_SINTETICO_FONE))
        .await.map_err(|e| e.to_string())?;
    let device_id = match choice {
        DeviceChoice::Posse { device_id, .. } | DeviceChoice::Rodizio { device_id } => device_id,
        DeviceChoice::Aguardar { seconds, .. } => return Err(format!("O celular da posse do número de teste volta em {} s.", seconds)),
        DeviceChoice::Nenhum { motivo } => return Err(format!("Nenhum celular autorizado da régua pode enviar: {}", motivo)),
    };
    let Some(device) = devices.into_iter().find(|d| d.id == device_id) else {
        return Err("Nenhum celular autorizado da régua está online.".into());
    };
    let serial = device_serial_of(&device);
    let campanha = db.ensure_live_cadence_campaign(cfg.company_id, "teste")?;
    crate::dispatcher::send_cadence_message(db.clone(), device, serial, TESTE_SINTETICO_FONE.to_string(), texto.clone(), campanha).await?;
    db.live_cadence_log("info", "teste_sintetico", "carta sintética de 30d enviada ao número de teste do dono (sem histórico no Konfiansa)");
    Ok(texto)
}

// ------------------------------------------------------------------
// Konfiansa (somente leitura)
// ------------------------------------------------------------------

fn in_list(ids: &[i64]) -> String {
    ids.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(",")
}

/// Títulos da carteira (credor + cobrador) nas situações aceitas, com a data do servidor.
/// `Encerrado`: título encerrado no Konfiansa; `Recebido`: tem recebimento lançado.
pub fn query_marcela_portfolio_sql(credor: i32, cobrador: i32) -> String {
    query_marcela_portfolio_sql_for(credor, cobrador, None)
}

/// Igual a `query_marcela_portfolio_sql`, opcionalmente só de um processo (revalidação no envio).
pub fn query_marcela_portfolio_sql_for(credor: i32, cobrador: i32, processo: Option<i64>) -> String {
    let filtro = processo.map(|p| format!(" AND p.CodProcesso={}", p)).unwrap_or_default();
    let situacoes = SITUACOES_ACEITAS.iter().map(|s| s.to_string()).collect::<Vec<_>>().join(",");
    format!(
        "SELECT p.CodProcesso AS Processo, p.CodDevedor AS Devedor, p.CodProcessoSituacao AS Situacao, \
         ISNULL(c.NomCliente,'') AS Empresa, ISNULL(c.NumCpfCnpj,'') AS Cnpj, \
         ISNULL(t.CodEspecie,'') AS Especie, ISNULL(t.CodTitulo,'') AS Titulo, \
         CONVERT(varchar(10), t.DtaVencimento, 23) AS Vencimento, \
         CASE WHEN t.DtaEncerrado IS NOT NULL OR t.TipEncerrado IS NOT NULL THEN 1 ELSE 0 END AS Encerrado, \
         CASE WHEN EXISTS (SELECT 1 FROM ProcessoRecebimentoTitulo r WHERE r.CodProcesso=t.CodProcesso AND r.CodTitulo=t.CodTitulo \
              AND ISNULL(r.CodParcela,'')=ISNULL(t.CodParcela,'')) THEN 1 ELSE 0 END AS Recebido, \
         CONVERT(varchar(10), CAST(GETDATE() AS date), 23) AS Hoje \
         FROM Processo p JOIN Cliente c ON c.CodCliente=p.CodDevedor JOIN ProcessoTitulo t ON t.CodProcesso=p.CodProcesso \
         WHERE p.CodCliente={credor} AND p.CodCobrador={cobrador} AND p.CodProcessoSituacao IN ({situacoes}) AND t.DtaVencimento IS NOT NULL{filtro} \
         ORDER BY p.CodProcesso, t.DtaVencimento",
        credor = credor, cobrador = cobrador, situacoes = situacoes, filtro = filtro
    )
}

/// Boletos/PIX/parcelas dos processos (último ano). Recebido há mais de 30 dias já foi baixado e
/// não conta; `QtdParcelas` vem da proposta de acordo ligada ao boleto (avulso = 1);
/// `Automatica` marca a boletagem automática e `Emissao` é a data de emissão do boleto.
pub fn query_charges_sql(processos: &[i64]) -> String {
    if processos.is_empty() { return String::new(); }
    format!(
        "SELECT b.CodProcesso AS Processo, ISNULL(pp.QtdParcela,1) AS QtdParcelas, CONVERT(varchar(10), b.DtaVencimento, 23) AS Vencimento, \
         CASE WHEN ISNULL(pp.TipPropostaAcordoBoletagem,0)=1 THEN 1 ELSE 0 END AS Automatica, \
         ISNULL(CONVERT(varchar(10), b.DtaDocumento, 23),'') AS Emissao, \
         CASE WHEN b.DtaRecebido IS NULL THEN 0 ELSE 1 END AS Recebido, \
         CASE WHEN ISNULL(b.CodCancelado,0)<>0 OR pp.DtaCancelado IS NOT NULL THEN 1 ELSE 0 END AS Cancelado \
         FROM Boleto b \
         LEFT JOIN ProcessoPropostaParcela ppp ON ppp.CodProcesso=b.CodProcesso AND ppp.CodBoleto=b.CodBoleto \
         LEFT JOIN ProcessoProposta pp ON pp.CodProcesso=ppp.CodProcesso AND pp.CodProcessoProposta=ppp.CodProcessoProposta \
         WHERE b.CodProcesso IN ({}) AND b.DtaVencimento IS NOT NULL AND b.DtaVencimento >= DATEADD(day,-365,CAST(GETDATE() AS date)) \
         AND (b.DtaRecebido IS NULL OR b.DtaRecebido >= DATEADD(day,-30,CAST(GETDATE() AS date)))",
        in_list(processos)
    )
}

/// Celulares ativos dos devedores: qualificados primeiro (maior qualificação), depois os mais novos.
pub fn query_phones_sql(devedores: &[i64]) -> String {
    if devedores.is_empty() { return String::new(); }
    format!(
        "SELECT t.CodCliente AS Devedor, ISNULL(t.NumDDD,'')+ISNULL(t.NumTelefone,'') AS Fone FROM ClienteTelefone t \
         WHERE t.CodCliente IN ({}) AND t.DtaCancelado IS NULL AND t.TipTelefone=1 \
         ORDER BY t.CodCliente, CASE WHEN ISNULL(t.CodContatoQualificacao,0)>0 THEN 0 ELSE 1 END, t.CodContatoQualificacao DESC, t.DtaCadastro DESC",
        in_list(devedores)
    )
}

fn v_i64(r: &Value, k: &str) -> Option<i64> {
    match r.get(k)? {
        Value::Number(n) => n.as_i64(),
        Value::Bool(b) => Some(*b as i64),
        Value::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

fn v_str(r: &Value, k: &str) -> String {
    r.get(k).and_then(Value::as_str).unwrap_or("").trim().to_string()
}

fn v_date(r: &Value, k: &str) -> Result<NaiveDate, String> {
    let s = v_str(r, k);
    let s = s.get(..10).unwrap_or(&s);
    NaiveDate::parse_from_str(s, "%Y-%m-%d").map_err(|_| format!("Konfiansa devolveu data inválida em {}.", k))
}

/// Monta os candidatos a partir das 3 consultas. Linha ilegível = erro (falha fechada).
pub fn parse_portfolio(titulos: &[Value], cobrancas: &[Value], telefones: &[Value]) -> Result<(NaiveDate, Vec<KonfiansaProcessCandidate>), String> {
    let mut hoje: Option<NaiveDate> = None;
    let mut ordem: Vec<i64> = Vec::new();
    let mut por_processo: HashMap<i64, KonfiansaProcessCandidate> = HashMap::new();
    for r in titulos {
        let processo = v_i64(r, "Processo").ok_or("Konfiansa devolveu processo inválido.")?;
        let h = v_date(r, "Hoje")?;
        hoje.get_or_insert(h);
        let c = por_processo.entry(processo).or_insert_with(|| {
            ordem.push(processo);
            KonfiansaProcessCandidate {
                processo,
                devedor: v_i64(r, "Devedor").unwrap_or(0),
                situacao: v_i64(r, "Situacao").unwrap_or(0) as i32,
                empresa: v_str(r, "Empresa"),
                cnpj: digits(&v_str(r, "Cnpj")),
                titulos: vec![],
                cobrancas: vec![],
                telefones: vec![],
            }
        });
        c.titulos.push(KonfiansaTitle {
            titulo: v_str(r, "Titulo"),
            especie: v_str(r, "Especie"),
            vencimento: v_date(r, "Vencimento")?,
            pago: v_i64(r, "Recebido").ok_or("Konfiansa devolveu recebimento inválido.")? != 0,
            quitado_em_outro: v_i64(r, "Encerrado").ok_or("Konfiansa devolveu encerramento inválido.")? != 0,
        });
    }
    for r in cobrancas {
        let processo = v_i64(r, "Processo").ok_or("Konfiansa devolveu cobrança sem processo.")?;
        let charge = KonfiansaCharge {
            qtd_parcelas: v_i64(r, "QtdParcelas").unwrap_or(1) as i32,
            vencimento: v_date(r, "Vencimento")?,
            recebido: v_i64(r, "Recebido").ok_or("Konfiansa devolveu cobrança ilegível.")? != 0,
            cancelado: v_i64(r, "Cancelado").ok_or("Konfiansa devolveu cobrança ilegível.")? != 0,
            automatica: v_i64(r, "Automatica").unwrap_or(0) != 0,
            emitido: v_date(r, "Emissao").ok(),
        };
        if let Some(c) = por_processo.get_mut(&processo) { c.cobrancas.push(charge); }
    }
    let mut fones: HashMap<i64, Vec<String>> = HashMap::new();
    for r in telefones {
        let devedor = v_i64(r, "Devedor").ok_or("Konfiansa devolveu telefone sem devedor.")?;
        let f = digits(&v_str(r, "Fone"));
        let lista = fones.entry(devedor).or_default();
        if !f.is_empty() && !lista.contains(&f) { lista.push(f); }
    }
    let mut out = Vec::with_capacity(ordem.len());
    for p in ordem {
        let mut c = por_processo.remove(&p).expect("processo");
        c.telefones = fones.get(&c.devedor).cloned().unwrap_or_default();
        out.push(c);
    }
    Ok((hoje.unwrap_or_else(|| chrono::Local::now().date_naive()), out))
}

/// Lê a carteira da Marcela no Konfiansa (3 consultas somente leitura). Qualquer erro = Err.
pub fn fetch_marcela_portfolio() -> Result<(NaiveDate, Vec<KonfiansaProcessCandidate>), String> {
    fetch_marcela_portfolio_for(None)
}

/// Carteira inteira ou um processo só.
pub fn fetch_marcela_portfolio_for(processo: Option<i64>) -> Result<(NaiveDate, Vec<KonfiansaProcessCandidate>), String> {
    let titulos = crate::konfiansa_sql::query(&query_marcela_portfolio_sql_for(MARCELA_CREDOR, MARCELA_COBRADOR, processo))?;
    let processos: Vec<i64> = titulos.iter().filter_map(|r| v_i64(r, "Processo")).collect::<HashSet<_>>().into_iter().collect();
    let devedores: Vec<i64> = titulos.iter().filter_map(|r| v_i64(r, "Devedor")).collect::<HashSet<_>>().into_iter().collect();
    let mut cobrancas = Vec::new();
    for lote in processos.chunks(400) {
        cobrancas.extend(crate::konfiansa_sql::query(&query_charges_sql(lote))?);
    }
    let mut telefones = Vec::new();
    for lote in devedores.chunks(400) {
        telefones.extend(crate::konfiansa_sql::query(&query_phones_sql(lote))?);
    }
    parse_portfolio(&titulos, &cobrancas, &telefones)
}

// ------------------------------------------------------------------
// VPS (hub-standalone -> Marcela), somente leitura e fail-closed
// ------------------------------------------------------------------

/// Só 200 com `ok: true` e resposta para TODO documento pedido passa.
pub fn parse_vps_response(status: u16, body: &Value, documentos: &[String]) -> Result<HashMap<String, VpsSuppressionResult>, String> {
    if status != 200 {
        return Err(format!("VPS respondeu HTTP {} à consulta de supressões: régua pausada.", status));
    }
    if body.get("ok").and_then(Value::as_bool) != Some(true) {
        return Err("VPS não confirmou as supressões (ok != true): régua pausada.".into());
    }
    let resultados = body.get("resultados").and_then(Value::as_object).ok_or("VPS sem resultados de supressão: régua pausada.")?;
    let mut out = HashMap::new();
    for doc in documentos {
        let item = resultados.get(doc).ok_or("VPS não respondeu por todos os documentos: régua pausada.")?;
        if item.get("cnpj_suprimido").and_then(Value::as_bool).is_none() {
            return Err("VPS respondeu sem cnpj_suprimido: régua pausada.".into());
        }
        let r: VpsSuppressionResult = serde_json::from_value(item.clone()).map_err(|_| "Resposta de supressão ilegível: régua pausada.".to_string())?;
        out.insert(doc.clone(), r);
    }
    Ok(out)
}

/// Endereço base do hub (`https://IP:8443`) a partir do `IP:porta` da configuração.
pub fn hub_base_url(hub_address: &str) -> Result<String, String> {
    let addr: std::net::SocketAddr = hub_address.trim().parse().map_err(|_| "Endereço do hub deve ser IP:porta.".to_string())?;
    let host = match addr.ip() {
        std::net::IpAddr::V4(ip) => ip.to_string(),
        std::net::IpAddr::V6(ip) => format!("[{}]", ip),
    };
    Ok(format!("https://{}:8443", host))
}

/// Consulta as supressões na VPS (`POST /api/desktop/regua/supressoes`), em lotes de até 500
/// documentos e 20 telefones. Qualquer falha devolve Err (a régua pausa sem enviar).
pub async fn fetch_vps_suppressions(
    hub_url: &str,
    hub_token: &str,
    janela_dias: u32,
    itens: &[(String, Vec<String>)],
) -> Result<HashMap<String, VpsSuppressionResult>, String> {
    if hub_token.trim().is_empty() {
        return Err("Token do hub não configurado: régua pausada.".into());
    }
    let itens: Vec<(String, Vec<String>)> = itens.iter()
        .map(|(doc, tels)| (digits(doc), tels.iter().map(|t| digits(t)).filter(|t| (8..=15).contains(&t.len())).take(20).collect::<Vec<_>>()))
        .filter(|(doc, tels)| !doc.is_empty() && !tels.is_empty())
        .collect();
    let mut out = HashMap::new();
    if itens.is_empty() { return Ok(out); }
    let url = format!("{}/api/desktop/regua/supressoes", hub_url.trim_end_matches('/'));
    let timeout = std::time::Duration::from_secs(25);
    let client = if crate::hub_client::usa_certificado_vps(&url) {
        crate::hub_client::client_vps(timeout)?
    } else {
        reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).timeout(timeout).build()
            .map_err(|_| "Falha ao preparar a conexão com o hub.".to_string())?
    };
    for lote in itens.chunks(500) {
        let corpo = serde_json::json!({
            "janela_dias": janela_dias,
            "itens": lote.iter().map(|(d, t)| serde_json::json!({"documento": d, "telefones": t})).collect::<Vec<_>>(),
        });
        let resp = client.post(&url).bearer_auth(hub_token.trim()).json(&corpo).send().await
            .map_err(|_| "VPS sem resposta à consulta de supressões: régua pausada.".to_string())?;
        let status = resp.status().as_u16();
        let body = resp.json::<Value>().await.unwrap_or(Value::Null);
        let docs: Vec<String> = lote.iter().map(|(d, _)| d.clone()).collect();
        out.extend(parse_vps_response(status, &body, &docs)?);
    }
    Ok(out)
}

// ------------------------------------------------------------------
// Governança, ciclo e envio (agendador)
// ------------------------------------------------------------------

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::db::{Database, LiveCadenceConfig, LiveCadenceItem};

/// Só master e gestor ligam a régua, editam os modelos, aprovam lote ou pulam item.
pub fn can_manage_cadence(role: &str) -> bool {
    role == "master" || role == "gestor"
}

/// Confere a configuração antes de salvar.
pub fn validate_config(cfg: &LiveCadenceConfig) -> Result<(), String> {
    if cfg.mode_30d != "confirm" && cfg.mode_30d != "auto" {
        return Err("Modo do 30d deve ser Confirmar lote ou Automático.".into());
    }
    if cfg.max_atraso_30d != 0 && !(30..=3650).contains(&cfg.max_atraso_30d) {
        return Err("Limite de atraso do aviso de 30 dias: use 0 (sem limite) ou de 30 dias para cima.".into());
    }
    if !locked_30d_template_ok(&cfg.template_30d) {
        return Err("O modelo de 30d precisa manter o bloco jurídico exato (empresa, CNPJ, processo, títulos e prazo de 48h); só o fechamento pode mudar.".into());
    }
    build_15d_message(&cfg.template_15d, "EMPRESA", None).map_err(|e| format!("Modelo de 15d: {}", e))?;
    let low = cfg.template_15d.to_lowercase();
    if low.contains("taxa") || low.contains("r$") || crate::dispatcher::find_link(&cfg.template_15d).is_some() {
        return Err("O modelo de 15d não pode ter valores, taxa ou link.".into());
    }
    if cfg.enabled && !cfg.dry_run && cfg.device_ids.is_empty() {
        return Err("Escolha pelo menos um celular antes de ligar o envio real.".into());
    }
    if cfg.company_id <= 0 {
        return Err("Empresa da régua inválida.".into());
    }
    Ok(())
}

/// Status inicial do item: simulação; 30d em Confirmar lote espera aprovação; o resto vai aprovado.
pub fn initial_item_status(stage: &str, dry_run: bool, mode_30d: &str) -> &'static str {
    if dry_run {
        "dry_run"
    } else if stage == "30d" && mode_30d != "auto" {
        "pending_approval"
    } else {
        "approved"
    }
}

/// CNPJ (14) e CPF (11) formatados para a carta; outro tamanho fica como veio.
pub fn fmt_document(doc: &str) -> String {
    let d = digits(doc);
    match d.len() {
        14 => format!("{}.{}.{}/{}-{}", &d[..2], &d[2..5], &d[5..8], &d[8..12], &d[12..]),
        11 => format!("{}.{}.{}-{}", &d[..3], &d[3..6], &d[6..9], &d[9..]),
        _ => d,
    }
}

/// Resumo de um ciclo (sem telefone nem documento).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CycleReport {
    pub candidatos: usize,
    pub elegiveis: usize,
    pub itens: usize,
    pub dry_run: bool,
    pub por_motivo: BTreeMap<String, usize>,
    /// Elegíveis por estágio ("15d", "30d"): a tela mostra quantos de cada aviso a varredura achou.
    #[serde(default)]
    pub por_estagio: BTreeMap<String, usize>,
    /// Itens abertos que esta varredura não achou mais e saíram da fila (`fora_da_varredura`).
    #[serde(default)]
    pub fora_da_varredura: usize,
}

/// Lote da consulta à VPS: um item por documento, com todos os celulares do CNPJ.
pub fn vps_items_for(cands: &[KonfiansaProcessCandidate]) -> Vec<(String, Vec<String>)> {
    let mut ordem: Vec<String> = Vec::new();
    let mut por_doc: HashMap<String, Vec<String>> = HashMap::new();
    for c in cands {
        let doc = digits(&c.cnpj);
        if doc.is_empty() { continue; }
        let lista = por_doc.entry(doc.clone()).or_insert_with(|| { ordem.push(doc.clone()); vec![] });
        for t in c.telefones.iter().filter_map(|t| normalize_mobile(t)) {
            if !lista.contains(&t) && lista.len() < 20 { lista.push(t); }
        }
    }
    ordem.into_iter().filter_map(|d| { let t = por_doc.remove(&d)?; (!t.is_empty()).then_some((d, t)) }).collect()
}

/// Texto do item para a decisão (15d ou 30d com bloco travado).
pub fn message_for(cfg: &LiveCadenceConfig, d: &CadenceDecision) -> Result<String, String> {
    match d.stage.as_deref() {
        Some("30d") => build_locked_30d_message(&cfg.template_30d, &d.empresa, &fmt_document(&d.cnpj), d.processo, &d.titulos_lines, None, d.processo as u64),
        Some("15d") => build_15d_message(&cfg.template_15d, &d.empresa, None),
        _ => Err("estágio inválido".into()),
    }
}

/// Planeja o ciclo com o que veio do Konfiansa e da VPS. Qualquer um com erro: registra, não
/// grava item nenhum e devolve Err (a régua pausa sem enviar).
pub fn plan_cycle(
    db: &Database,
    portfolio: Result<(NaiveDate, Vec<KonfiansaProcessCandidate>), String>,
    vps: Result<HashMap<String, VpsSuppressionResult>, String>,
    cfg: &LiveCadenceConfig,
    dry_run: bool,
) -> Result<CycleReport, String> {
    let (today, cands) = match portfolio {
        Ok(p) => p,
        Err(e) => {
            db.live_cadence_log("erro", "konfiansa_indisponivel", &e);
            return Err(format!("Konfiansa indisponível: régua pausada sem enviar ({})", e));
        }
    };
    let vps = match vps {
        Ok(v) => v,
        Err(e) => {
            db.live_cadence_log("erro", "vps_indisponivel", &e);
            return Err(format!("VPS indisponível: régua pausada sem enviar ({})", e));
        }
    };
    let mut excluidos = HashSet::new();
    for c in &cands {
        for t in c.telefones.iter().filter_map(|t| normalize_mobile(t)) {
            if db.live_cadence_excluded_phone(&t) { excluidos.insert(crate::db::Database::opt_out_key(&t)); }
        }
    }
    let decisoes = evaluate_candidates(&cands, today, &vps, &excluidos, &db.live_cadence_sent_signatures(), &db.live_cadence_recent_cnpj_sends(), cfg.max_atraso_30d);
    let mut rel = CycleReport { candidatos: cands.len(), dry_run, ..Default::default() };
    let mut vistos: HashSet<(i64, String, String)> = HashSet::new();
    for d in &decisoes {
        if let Some(m) = &d.blocked {
            *rel.por_motivo.entry(m.clone()).or_default() += 1;
            continue;
        }
        let (Some(stage), Some(phone)) = (d.stage.as_deref(), d.phone.as_deref()) else { continue };
        rel.elegiveis += 1;
        *rel.por_estagio.entry(stage.to_string()).or_default() += 1;
        vistos.insert((d.processo, stage.to_string(), d.signature.clone()));
        let texto = match message_for(cfg, d) {
            Ok(t) => t,
            Err(e) => {
                *rel.por_motivo.entry("campo_vazio".into()).or_default() += 1;
                db.live_cadence_log("aviso", "texto_recusado", &format!("processo {}: {}", d.processo, e));
                continue;
            }
        };
        let status = initial_item_status(stage, dry_run, &cfg.mode_30d);
        db.live_cadence_upsert_item(d.processo, d.situacao, &d.cnpj, &d.empresa, stage, phone, &d.titulos_lines, &d.signature, &texto, status)?;
        rel.itens += 1;
    }
    // Item aberto que a varredura não acha mais (virou 30d, pagou, entrou em acordo, saiu da
    // carteira) sai da fila; antes ficava aprovado para sempre e inflava o 15d do painel.
    let motivo = |processo: i64, stage: &str| -> String {
        match decisoes.iter().find(|d| d.processo == processo) {
            None => "fora_da_carteira".into(),
            Some(d) => match (&d.blocked, d.stage.as_deref()) {
                (Some(m), _) => m.clone(),
                (None, Some("30d")) if stage == "15d" => "virou_30d".into(),
                (None, Some(s)) if s == stage => "titulos_mudaram".into(),
                _ => "mudou_estagio".into(),
            },
        }
    };
    rel.fora_da_varredura = db.live_cadence_retire_unseen(&vistos, &motivo)?;
    db.live_cadence_log("info", "ciclo", &serde_json::to_string(&rel).unwrap_or_default());
    Ok(rel)
}

static CYCLE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn fetch_portfolio_for(processo: Option<i64>) -> Result<(NaiveDate, Vec<KonfiansaProcessCandidate>), String> {
    tokio::task::spawn_blocking(move || fetch_marcela_portfolio_for(processo)).await.map_err(|e| format!("consulta ao Konfiansa: {}", e))?
}

async fn fetch_vps_for(cands: &[KonfiansaProcessCandidate]) -> Result<HashMap<String, VpsSuppressionResult>, String> {
    let cfg = crate::config::load_config();
    let base = hub_base_url(&cfg.hub_address)?;
    fetch_vps_suppressions(&base, &cfg.hub_token, JANELA_CONVERSA_DIAS, &vps_items_for(cands)).await
}

/// Ciclo completo: Konfiansa -> VPS -> decisões -> fila. `force_dry_run` (varredura manual com a
/// régua desligada) só gera prévia.
pub async fn run_cycle(db: Arc<Database>, force_dry_run: bool) -> Result<CycleReport, String> {
    let _ciclo = CYCLE_LOCK.lock().await;
    let cfg = db.live_cadence_config();
    let dry_run = force_dry_run || cfg.dry_run || !cfg.enabled;
    let portfolio = fetch_portfolio_for(None).await;
    let vps = match &portfolio {
        Ok((_, cands)) => fetch_vps_for(cands).await,
        Err(_) => Err("não consultada (Konfiansa falhou)".into()),
    };
    tokio::task::spawn_blocking(move || plan_cycle(&db, portfolio, vps, &cfg, dry_run))
        .await.map_err(|e| e.to_string())?
}

/// Revalidação na hora do envio: o processo continua elegível no mesmo estágio, com a mesma
/// assinatura e o mesmo telefone. Telefone diferente volta o item para a fila (30d em Confirmar
/// lote pede nova aprovação).
async fn revalidate(db: &Arc<Database>, cfg: &LiveCadenceConfig, item: &LiveCadenceItem) -> Result<CadenceDecision, String> {
    let (today, cands) = fetch_portfolio_for(Some(item.processo)).await.map_err(|e| format!("konfiansa_indisponivel: {}", e))?;
    let vps = fetch_vps_for(&cands).await.map_err(|e| format!("vps_indisponivel: {}", e))?;
    let (db2, max_atraso_30d) = (db.clone(), cfg.max_atraso_30d);
    let decisoes = tokio::task::spawn_blocking(move || {
        let mut excluidos = HashSet::new();
        for c in &cands {
            for t in c.telefones.iter().filter_map(|t| normalize_mobile(t)) {
                if db2.live_cadence_excluded_phone(&t) { excluidos.insert(crate::db::Database::opt_out_key(&t)); }
            }
        }
        evaluate_candidates(&cands, today, &vps, &excluidos, &db2.live_cadence_sent_signatures(), &db2.live_cadence_recent_cnpj_sends(), max_atraso_30d)
    }).await.map_err(|e| e.to_string())?;
    let d = decisoes.into_iter().find(|d| d.processo == item.processo).ok_or("ja_pago")?;
    if let Some(m) = &d.blocked { return Err(m.clone()); }
    if d.stage.as_deref() != Some(item.stage.as_str()) || d.signature != item.signature {
        return Err("titulos_mudaram".into());
    }
    let phone = d.phone.clone().unwrap_or_default();
    if phone != item.phone {
        let texto = message_for(cfg, &d)?;
        let status = initial_item_status(&item.stage, false, &cfg.mode_30d);
        db.live_cadence_upsert_item(d.processo, d.situacao, &d.cnpj, &d.empresa, &item.stage, &phone, &d.titulos_lines, &d.signature, &texto, status)?;
        return Err("telefone_trocado".into());
    }
    Ok(d)
}

/// Até quantos envios uma rodada do agendador faz (o intervalo entre eles vem da fila da rede).
const ENVIOS_POR_RODADA: usize = 3;

/// Ordem de envio dos aprovados: alterna 15d e 30d (cada estágio na ordem de chegada), começando
/// pelo estágio que não foi o último enviado. Antes a fila era só por ItemId e o 15d esperava
/// dias atrás de centenas de 30d (03/12: 74 lembretes de 15d parados atrás de 124 avisos de 30d).
pub fn interleave_by_stage(items: Vec<LiveCadenceItem>, last_sent_stage: Option<&str>) -> Vec<LiveCadenceItem> {
    let mut stages: Vec<String> = Vec::new();
    for i in &items { if !stages.contains(&i.stage) { stages.push(i.stage.clone()); } }
    // Quem foi o último a sair vai para o fim da vez.
    if let Some(last) = last_sent_stage {
        if let Some(pos) = stages.iter().position(|s| s == last) {
            let s = stages.remove(pos);
            stages.push(s);
        }
    }
    let mut queues: Vec<std::collections::VecDeque<LiveCadenceItem>> = stages.iter()
        .map(|st| items.iter().filter(|i| &i.stage == st).cloned().collect()).collect();
    let mut out = Vec::with_capacity(items.len());
    while queues.iter().any(|q| !q.is_empty()) {
        for q in queues.iter_mut() { if let Some(i) = q.pop_front() { out.push(i); } }
    }
    out
}

// Serializa as rodadas de envio (a variação por IA é gerada dentro da rodada).
static RODADA_ENVIO: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn approved_message_with_variation(item: &LiveCadenceItem, ai: &CadenceAiVariation) -> Result<String, String> {
    let aprovado = &item.message;
    match item.stage.as_str() {
        "30d" => {
            let cnpj = fmt_document(&item.cnpj);
            let conferir = |texto: &str| verify_30d_invariants(texto, &item.empresa, &cnpj, item.processo, &item.titulos);
            conferir(aprovado)?;
            if let Some(fechamento) = ai.closing.as_deref() {
                let core = render_30d_core(&item.empresa, &cnpj, item.processo, &item.titulos);
                let variado = format!("{core}\n\n{fechamento}");
                if conferir(&variado).is_ok() {
                    return Ok(variado);
                }
            }
        }
        "15d" => {
            if let Some(variado) = ai.text_15d.as_ref() {
                let empresa = item.empresa.trim();
                let tem_sair = aprovado.split(|c: char| !c.is_alphanumeric())
                    .any(|palavra| palavra.eq_ignore_ascii_case("sair"));
                if !tem_sair && valid_15d_variant(variado)
                    && (empresa.is_empty() || aprovado.contains(empresa) == variado.contains(empresa))
                {
                    return Ok(variado.clone());
                }
            }
        }
        _ => return Err("estágio inválido".into()),
    }
    Ok(aprovado.clone())
}

/// Envia os itens aprovados (régua ligada, fora da simulação, dentro da janela comercial).
pub async fn send_approved_items(db: Arc<Database>) -> Result<usize, String> {
    let _rodada = RODADA_ENVIO.lock().await;
    let cfg = db.live_cadence_config();
    if !cfg.enabled || cfg.dry_run || !crate::dispatcher::within_send_window() {
        return Ok(0);
    }
    let chain = cadence_ai_chain(&db, cfg.company_id);
    let mut enviados = 0;
    let fila = interleave_by_stage(db.live_cadence_items_with_status("approved"), db.live_cadence_last_sent_stage().as_deref());
    for item in fila.into_iter().take(ENVIOS_POR_RODADA) {
        let decisao = match revalidate(&db, &cfg, &item).await {
            Ok(decisao) => decisao,
            Err(motivo) => {
                if motivo.starts_with("konfiansa_indisponivel") || motivo.starts_with("vps_indisponivel") {
                    db.live_cadence_log("erro", "revalidacao_falhou", &motivo);
                    return Err(motivo);
                }
                if motivo != "telefone_trocado" {
                    let _ = db.live_cadence_set_status(item.item_id, &["approved"], "bloqueado", &motivo);
                }
                db.live_cadence_log("info", "revalidacao", &format!("processo {}: {}", item.processo, motivo));
                continue;
            }
        };
        let db_pick = db.clone();
        let (cfg_pick, phone_pick) = (cfg.clone(), item.phone.clone());
        let (choice, devices) = tokio::task::spawn_blocking(move || pick_device_for(&db_pick, &cfg_pick, &phone_pick))
            .await.map_err(|e| e.to_string())?;
        let (device_id, como) = match choice {
            DeviceChoice::Posse { device_id, motivo } => (device_id, format!("posse ({})", motivo)),
            DeviceChoice::Rodizio { device_id } => (device_id, "rodízio".to_string()),
            DeviceChoice::Aguardar { device_id, seconds } => {
                db.live_cadence_log("info", "aguarda_posse", &format!("processo {}: aparelho #{} da posse volta em {} s", item.processo, device_id, seconds));
                continue;
            }
            DeviceChoice::Nenhum { motivo } => {
                db.live_cadence_log("aviso", "sem_aparelho", &motivo);
                break;
            }
        };
        let Some(device) = devices.into_iter().find(|d| d.id == device_id) else { continue };
        let ai = generate_ai_variation(&chain, &cfg, &decisao).await;
        if db.live_cadence_config() != cfg || !crate::dispatcher::within_send_window() {
            break;
        }
        if !db.live_cadence_item(item.item_id).is_some_and(|atual|
            atual.status == "approved" && atual.phone == item.phone && atual.message == item.message
        ) || db.live_cadence_excluded_phone(&item.phone) {
            continue;
        }
        let texto = match approved_message_with_variation(&item, &ai) {
            Ok(texto) => texto,
            Err(motivo) => {
                db.live_cadence_set_status(item.item_id, &["approved"], "bloqueado", &motivo)?;
                continue;
            }
        };
        let serial = device_serial_of(&device);
        if let Ok(mut g) = LAST_CADENCE_DEVICE.lock() { *g = Some(device.id); }
        db.live_cadence_log("info", "aparelho", &format!("processo {}: {} por {}", item.processo, device.name, como));
        let campanha = db.ensure_live_cadence_campaign(cfg.company_id, &item.stage)?;
        let res = crate::dispatcher::send_cadence_message(db.clone(), device.clone(), serial.clone(), item.phone.clone(), texto.clone(), campanha).await;
        match res {
            Ok(()) => {
                if let Err(e) = db.live_cadence_mark_sent(item.item_id, campanha, &texto) {
                    let _ = db.live_cadence_set_status(item.item_id, &["approved"], "incerto", "falha ao registrar envio confirmado");
                    return Err(e);
                }
                enviados += 1;
                db.live_cadence_log("info", "enviado", &format!("processo {} estágio {} (registrar no Konfiansa à mão)", item.processo, item.stage));
            }
            Err(e) if e.starts_with("SEM_WHATSAPP") => {
                let _ = db.add_no_whatsapp(device.company_id, &item.phone, "regua_ao_vivo");
                let _ = db.live_cadence_set_status(item.item_id, &["approved"], "sem_whatsapp", "número sem WhatsApp; próximo celular no próximo ciclo");
                db.live_cadence_log("aviso", "sem_whatsapp", &format!("processo {}", item.processo));
            }
            Err(e) if e.starts_with("INCERTO") || e.starts_with("PARCIAL") || e.contains("pode ter saído") => {
                let _ = db.live_cadence_set_status(item.item_id, &["approved"], "incerto", &e);
                db.live_cadence_log("erro", "envio_incerto", &format!("processo {}", item.processo));
            }
            Err(e) if e.starts_with(crate::adb_manager::AdbManager::DIGITACAO_FAIL_PREFIX) => {
                // A espera supera o prazo da posse e permite que o rodízio assuma o item aprovado.
                crate::dispatcher::cadence_bench_device(&serial, crate::dispatcher::TYPING_FAIL_REST_SECS);
                db.live_cadence_log("aviso", "digitacao_falhou", &format!("{}: {}", device.name, e));
            }
            // Nada foi digitado (vez na rede, teto, descanso, limite, freio, aparelho ocupado): o item
            // continua aprovado e só este aparelho sai da vez; o próximo item vai por outro.
            Err(e) if e.starts_with(crate::dispatcher::CADENCE_WAIT_PREFIX) || e.starts_with("APARELHO:") => {
                crate::dispatcher::cadence_bench_device(&serial, 120);
                db.live_cadence_log("info", "aparelho_espera", &format!("processo {}: {} {}", item.processo, device.name, e));
            }
            Err(e) => {
                let _ = db.live_cadence_set_status(item.item_id, &["approved"], "failed", &e);
                db.live_cadence_log("aviso", "envio_falhou", &format!("processo {}: {}", item.processo, e));
            }
        }
    }
    Ok(enviados)
}

// ------------------------------------------------------------------
// Item 67: escolha do aparelho com hierarquia de posse e rodízio
// ------------------------------------------------------------------

/// Espera máxima pelo aparelho que tem a posse do devedor (descanso curto do chip, vez na rede):
/// passando disso, o aviso vai pelo rodízio (o 30d tem prazo de 48 h).
pub const POSSE_ESPERA_MAX_SEGUNDOS: u64 = 600;
/// Janela em que uma resposta recebida num aparelho de negociador conta como conversa humana recente.
pub const NEGOCIADOR_CONVERSA_DIAS: u32 = 7;

/// Quem tem a posse do devedor no Esfera (dados locais, por telefone).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DebtorPosse {
    /// Aparelho que recebeu a última resposta do devedor (`ESF_ReplyInbound`): conversa já aberta.
    pub conversation_device: Option<i32>,
    /// Aparelho do último envio confirmado ao devedor (`ESF_ChipAttempt`, `Outcome='enviado'`).
    pub last_send_device: Option<i32>,
}

/// Situação de um celular escolhido na tela da Régua na hora do envio.
#[derive(Debug, Clone, PartialEq)]
pub struct CadenceDeviceCandidate {
    /// `ESF_Device.rowid`.
    pub device_id: i32,
    pub device_number: i32,
    pub name: String,
    pub online: bool,
    /// Trava que não passa sozinha logo (sem chip, chip banido ou restrito, rede pausada).
    pub blocked: Option<String>,
    /// Segundos até caber de novo (descanso do chip, limite por hora/dia, freio, aparelho na espera).
    pub wait_seconds: u64,
    /// Negociador com sessão aprovada ou ativa no aparelho (`ESF_DevicePermissionRequest`).
    pub in_use_by_negotiator: bool,
    /// Aparelho vinculado a um colaborador (`ESF_DeviceAssignment`): é do negociador.
    pub negotiator_owned: bool,
    /// Aparelho do negociador recebeu resposta de devedor nos últimos `NEGOCIADOR_CONVERSA_DIAS`.
    pub negotiator_recent_human: bool,
    /// Avisos da régua já tentados hoje por este aparelho (para o rodízio justo).
    pub load_today: i64,
}

impl CadenceDeviceCandidate {
    /// Proibido pela hierarquia: negociador usando agora, ou aparelho de negociador com conversa humana recente.
    pub fn forbidden(&self) -> Option<&'static str> {
        if self.in_use_by_negotiator { return Some("em uso por negociador"); }
        if self.negotiator_owned && self.negotiator_recent_human { return Some("aparelho de negociador com conversa recente"); }
        None
    }
    fn ready(&self) -> bool {
        self.online && self.blocked.is_none() && self.wait_seconds == 0 && self.forbidden().is_none()
    }
}

/// Resultado da escolha.
#[derive(Debug, Clone, PartialEq)]
pub enum DeviceChoice {
    /// Aparelho que já tem a posse da conversa ou do devedor.
    Posse { device_id: i32, motivo: &'static str },
    /// Rodízio entre os escolhidos prontos.
    Rodizio { device_id: i32 },
    /// O aparelho da posse volta em pouco tempo: o item espera a próxima rodada.
    Aguardar { device_id: i32, seconds: u64 },
    /// Nenhum escolhido pode enviar agora.
    Nenhum { motivo: String },
}

/// Ordem de escolha (só entre os celulares escolhidos na tela, já filtrados em `cands`):
/// (a) o aparelho da posse (conversa primeiro, depois o último envio), se online e permitido;
///     com espera curta, aguarda; travado ou espera longa, segue para o rodízio;
/// (b) rodízio justo entre os prontos: menos avisos hoje e, no empate, o seguinte ao último usado;
/// (c) aparelho em uso por negociador (ou dele com conversa recente) nunca é usado.
pub fn choose_cadence_device(cands: &[CadenceDeviceCandidate], posse: &DebtorPosse, last_used: Option<i32>) -> DeviceChoice {
    let by_id = |id: i32| cands.iter().find(|c| c.device_id == id);
    let mut posse_ids: Vec<(i32, &'static str)> = Vec::new();
    if let Some(id) = posse.conversation_device { posse_ids.push((id, "conversa com o devedor")); }
    if let Some(id) = posse.last_send_device {
        if !posse_ids.iter().any(|(p, _)| *p == id) { posse_ids.push((id, "último envio ao devedor")); }
    }
    for (id, motivo) in posse_ids {
        let Some(c) = by_id(id) else { continue };
        if !c.online || c.blocked.is_some() || c.forbidden().is_some() { continue; }
        if c.wait_seconds == 0 { return DeviceChoice::Posse { device_id: id, motivo }; }
        if c.wait_seconds <= POSSE_ESPERA_MAX_SEGUNDOS { return DeviceChoice::Aguardar { device_id: id, seconds: c.wait_seconds }; }
    }
    let mut prontos: Vec<&CadenceDeviceCandidate> = cands.iter().filter(|c| c.ready()).collect();
    if prontos.is_empty() {
        let motivo = if cands.is_empty() {
            "nenhum celular escolhido na régua".to_string()
        } else {
            cands.iter().map(|c| {
                let porque = if !c.online { "offline".to_string() }
                    else if let Some(f) = c.forbidden() { f.to_string() }
                    else if let Some(b) = &c.blocked { b.clone() }
                    else { format!("espera {} s", c.wait_seconds) };
                format!("{}: {}", c.name, porque)
            }).collect::<Vec<_>>().join("; ")
        };
        return DeviceChoice::Nenhum { motivo };
    }
    // Empate de carga: começa no primeiro id depois do último usado, em ciclo.
    let after_last = |id: i32| -> (bool, i32) { match last_used { Some(l) => (id <= l, id), None => (false, id) } };
    prontos.sort_by_key(|c| (c.load_today, after_last(c.device_id)));
    DeviceChoice::Rodizio { device_id: prontos[0].device_id }
}

/// Celular escolhido na tela da Régua (chave salva: `esferaDeviceId` ou serial).
fn device_selected(cfg: &LiveCadenceConfig, d: &crate::db::Device) -> bool {
    cfg.device_ids.iter().any(|id| d.esfera_device_id.as_deref() == Some(id.as_str()) || d.serial == *id)
}

/// Último aparelho usado pela régua (desempate do rodízio).
static LAST_CADENCE_DEVICE: std::sync::Mutex<Option<i32>> = std::sync::Mutex::new(None);

/// Candidatos (só os escolhidos na tela) com posse, travas e carga.
pub fn cadence_candidates(db: &Database, cfg: &LiveCadenceConfig) -> (Vec<CadenceDeviceCandidate>, Vec<crate::db::Device>) {
    let devices: Vec<crate::db::Device> = db.get_devices(cfg.company_id).into_iter().filter(|d| device_selected(cfg, d)).collect();
    let negociador = db.cadence_negotiator_devices(cfg.company_id);
    let cands = devices.iter().map(|d| {
        let (in_use, owned) = negociador.get(&d.id).copied().unwrap_or((false, false));
        let online = d.status == "online";
        let (blocked, wait_seconds) = if online { crate::dispatcher::cadence_device_readiness(db, d) } else { (None, 0) };
        CadenceDeviceCandidate {
            device_id: d.id,
            device_number: d.device_number,
            name: d.name.clone(),
            online,
            blocked,
            wait_seconds,
            in_use_by_negotiator: in_use,
            negotiator_owned: owned,
            negotiator_recent_human: owned && db.cadence_device_recent_reply(d.id, NEGOCIADOR_CONVERSA_DIAS),
            load_today: db.cadence_load_today(d.id),
        }
    }).collect();
    (cands, devices)
}

/// Escolhe o aparelho do item pela hierarquia de posse e pelo rodízio.
fn pick_device_for(db: &Database, cfg: &LiveCadenceConfig, phone: &str) -> (DeviceChoice, Vec<crate::db::Device>) {
    let (cands, devices) = cadence_candidates(db, cfg);
    let posse = db.cadence_debtor_posse(phone);
    let last = LAST_CADENCE_DEVICE.lock().ok().and_then(|g| *g);
    (choose_cadence_device(&cands, &posse, last), devices)
}

fn device_serial_of(d: &crate::db::Device) -> String {
    d.current_adb_address.clone().filter(|a| !a.trim().is_empty()).unwrap_or_else(|| d.serial.clone())
}

/// Intervalo do agendador.
const CICLO_SEGUNDOS: u64 = 600;

/// Agendador em segundo plano: só age com a régua ligada. Ciclo com erro (Konfiansa ou VPS)
/// não envia nada naquela rodada.
pub fn start_worker(db: Arc<Database>) {
    tauri::async_runtime::spawn(async move {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(CICLO_SEGUNDOS)).await;
            let cfg = db.live_cadence_config();
            if !cfg.enabled { continue; }
            match run_cycle(db.clone(), false).await {
                Ok(_) => {
                    if let Err(e) = send_approved_items(db.clone()).await {
                        eprintln!("[REGUA] envio pausado: {}", e);
                    }
                }
                Err(e) => eprintln!("[REGUA] ciclo pausado: {}", e),
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;
    use std::collections::{HashMap, HashSet};

    const CNPJ: &str = "00000000000100";
    const FONE1: &str = "75988052539";
    const FONE2: &str = "75988050000";

    fn d(y: i32, m: u32, dia: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, dia).unwrap()
    }

    fn hoje() -> NaiveDate {
        d(2026, 11, 25)
    }

    fn titulo(t: &str, venc: NaiveDate) -> KonfiansaTitle {
        KonfiansaTitle { titulo: t.into(), especie: "DP".into(), vencimento: venc, pago: false, quitado_em_outro: false }
    }

    fn proc_(processo: i64, cnpj: &str, titulos: Vec<KonfiansaTitle>) -> KonfiansaProcessCandidate {
        KonfiansaProcessCandidate {
            processo,
            devedor: processo * 10,
            situacao: 48,
            empresa: "EMPRESA TESTE LTDA".into(),
            cnpj: cnpj.into(),
            titulos,
            cobrancas: vec![],
            telefones: vec![FONE1.into(), FONE2.into()],
        }
    }

    fn vps_limpa(cnpj: &str) -> HashMap<String, VpsSuppressionResult> {
        let mut m = HashMap::new();
        m.insert(cnpj.to_string(), VpsSuppressionResult::default());
        m
    }

    fn avaliar(c: &[KonfiansaProcessCandidate], vps: &HashMap<String, VpsSuppressionResult>) -> Vec<CadenceDecision> {
        evaluate_candidates(c, hoje(), vps, &HashSet::new(), &HashSet::new(), &HashMap::new(), 0)
    }

    fn um(c: KonfiansaProcessCandidate) -> CadenceDecision {
        let cnpj = c.cnpj.clone();
        avaliar(&[c], &vps_limpa(&cnpj)).remove(0)
    }

    #[test]
    fn live_cadence_consultas_passam_na_trava_de_somente_leitura() {
        for sql in [query_marcela_portfolio_sql(598, 151), query_marcela_portfolio_sql_for(598, 151, Some(1)), query_charges_sql(&[1, 2]), query_phones_sql(&[1, 2])] {
            assert_eq!(crate::konfiansa_sql::validar_somente_leitura(&sql), Ok(()), "{}", sql);
        }
    }

    #[test]
    fn live_cadence_estagio_pela_idade_do_titulo_mais_antigo() {
        let r = um(proc_(1, CNPJ, vec![titulo("A", d(2026, 11, 11))]));
        assert_eq!((r.stage.as_deref(), r.blocked.as_deref(), r.dias_atraso), (None, Some("abaixo_15d"), 14));
        let r = um(proc_(1, CNPJ, vec![titulo("A", d(2026, 11, 10))]));
        assert_eq!((r.stage.as_deref(), r.dias_atraso), (Some("15d"), 15));
        let r = um(proc_(1, CNPJ, vec![titulo("A", d(2026, 11, 9))]));
        assert_eq!((r.stage.as_deref(), r.dias_atraso), (Some("15d"), 16));
        let r = um(proc_(1, CNPJ, vec![titulo("A", d(2026, 10, 27))]));
        assert_eq!((r.stage.as_deref(), r.dias_atraso), (Some("15d"), 29));
        let r = um(proc_(1, CNPJ, vec![titulo("A", d(2026, 10, 26)), titulo("B", d(2026, 11, 20))]));
        assert_eq!((r.stage.as_deref(), r.dias_atraso), (Some("30d"), 30), "30+ pula o 15d");
        let r = um(proc_(1, CNPJ, vec![titulo("A", d(2026, 11, 11))]));
        assert_eq!(r.stage, None, "14 dias ainda não entra");
    }

    #[test]
    fn live_cadence_situacoes_aceitas_e_bloqueadas() {
        for s in [1, 3, 9, 25, 48] {
            let mut c = proc_(1, CNPJ, vec![titulo("A", d(2026, 10, 1))]);
            c.situacao = s;
            assert_eq!(um(c).stage.as_deref(), Some("30d"), "situação {}", s);
        }
        for s in [2, 5, 12, 36, 46] {
            let mut c = proc_(1, CNPJ, vec![titulo("A", d(2026, 10, 1))]);
            c.situacao = s;
            let r = um(c);
            assert_eq!((r.stage, r.blocked.as_deref()), (None, Some("situacao_fora")), "situação {}", s);
        }
    }

    #[test]
    fn live_cadence_pix_vencido_nao_bloqueia_mas_parcelamento_e_cobranca_no_prazo_bloqueiam() {
        let cobranca = |qtd: i32, venc: NaiveDate, recebido: bool| KonfiansaCharge { qtd_parcelas: qtd, vencimento: venc, recebido, cancelado: false, automatica: false, emitido: None };
        let mut c = proc_(1, CNPJ, vec![titulo("A", d(2026, 10, 1))]);
        c.cobrancas = vec![cobranca(1, d(2026, 11, 1), false)];
        assert_eq!(um(c).stage.as_deref(), Some("30d"), "PIX à vista vencido e não pago não trava a régua");
        let mut c = proc_(1, CNPJ, vec![titulo("A", d(2026, 10, 1))]);
        c.cobrancas = vec![cobranca(3, d(2026, 11, 1), false)];
        assert_eq!(um(c).blocked.as_deref(), Some("acordo_ativo"), "parcelamento vivo");
        let mut c = proc_(1, CNPJ, vec![titulo("A", d(2026, 10, 1))]);
        c.cobrancas = vec![cobranca(1, d(2026, 11, 25), false)];
        assert_eq!(um(c).blocked.as_deref(), Some("acordo_ativo"), "boleto/PIX ainda no prazo (vence hoje)");
        let mut c = proc_(1, CNPJ, vec![titulo("A", d(2026, 10, 1))]);
        c.cobrancas = vec![cobranca(1, d(2026, 11, 1), true)];
        assert_eq!(um(c).blocked.as_deref(), Some("ja_pago"), "pagamento recebido aguardando baixa");
        let mut c = proc_(1, CNPJ, vec![titulo("A", d(2026, 10, 1))]);
        c.cobrancas = vec![KonfiansaCharge { qtd_parcelas: 3, vencimento: d(2026, 12, 1), recebido: false, cancelado: true, automatica: false, emitido: None }];
        assert_eq!(um(c).stage.as_deref(), Some("30d"), "cobrança cancelada não conta");
    }

    #[test]
    fn live_cadence_item106_boletagem_automatica_e_acordo_antigo_de_negociador_nao_protegem() {
        let cob = |qtd: i32, venc: NaiveDate, automatica: bool, emitido: Option<NaiveDate>| KonfiansaCharge {
            qtd_parcelas: qtd, vencimento: venc, recebido: false, cancelado: false, automatica, emitido,
        };
        let com = |cs: Vec<KonfiansaCharge>| {
            let mut c = proc_(1, CNPJ, vec![titulo("A", d(2026, 10, 1))]);
            c.cobrancas = cs;
            um(c)
        };
        // Caso de 26/11: boletagem automática emitida na véspera, vencendo hoje.
        assert_eq!(com(vec![cob(1, d(2026, 11, 25), true, Some(d(2026, 11, 24)))]).stage.as_deref(), Some("30d"), "boletagem automática não protege");
        // Negociador: até 7 dias de emitido protege; com 8, não.
        assert_eq!(com(vec![cob(1, d(2026, 11, 30), false, Some(d(2026, 11, 18)))]).blocked.as_deref(), Some("acordo_ativo"), "negociador com 7 dias protege");
        assert_eq!(com(vec![cob(1, d(2026, 11, 30), false, Some(d(2026, 11, 17)))]).stage.as_deref(), Some("30d"), "negociador com 8 dias não protege");
        // Sem data de emissão: falha fechada (protege).
        assert_eq!(com(vec![cob(1, d(2026, 11, 30), false, None)]).blocked.as_deref(), Some("acordo_ativo"), "sem emissão protege");
        // Parcelamento vigente protege sempre, mesmo antigo ou vindo da boletagem.
        assert_eq!(com(vec![cob(3, d(2026, 11, 1), false, Some(d(2026, 9, 1)))]).blocked.as_deref(), Some("acordo_ativo"), "parcelamento antigo protege");
        assert_eq!(com(vec![cob(2, d(2026, 12, 1), true, Some(d(2026, 11, 24)))]).blocked.as_deref(), Some("acordo_ativo"), "parcelamento protege mesmo automático");
        // Boletagem junto de boleto recente de negociador: o do negociador segura.
        assert_eq!(
            com(vec![cob(1, d(2026, 11, 25), true, Some(d(2026, 11, 24))), cob(1, d(2026, 11, 26), false, Some(d(2026, 11, 25)))]).blocked.as_deref(),
            Some("acordo_ativo"), "negociador recente segura");
        // Pagamento recebido de boleto automático continua ja_pago.
        let mut pago = cob(1, d(2026, 11, 25), true, Some(d(2026, 11, 24)));
        pago.recebido = true;
        assert_eq!(com(vec![pago]).blocked.as_deref(), Some("ja_pago"), "pagamento conta mesmo na boletagem");
    }

    #[test]
    fn live_cadence_item106_parse_e_consulta_da_boletagem() {
        let sql = query_charges_sql(&[1]);
        assert!(sql.contains("TipPropostaAcordoBoletagem") && sql.contains("AS Automatica") && sql.contains("b.DtaDocumento"));
        let titulos = serde_json::json!([{"Processo": 1, "Devedor": 10, "Situacao": 48, "Empresa": "E", "Cnpj": "1", "Especie": "DP", "Titulo": "1", "Vencimento": "2026-10-01", "Encerrado": 0, "Recebido": 0, "Hoje": "2026-11-25"}]);
        let cob = serde_json::json!([
            {"Processo": 1, "QtdParcelas": 1, "Vencimento": "2026-11-25", "Recebido": 0, "Cancelado": 0, "Automatica": 1, "Emissao": "2026-11-24"},
            {"Processo": 1, "QtdParcelas": 1, "Vencimento": "2026-11-26", "Recebido": 0, "Cancelado": 0, "Automatica": 0, "Emissao": ""}
        ]);
        let (_, lista) = parse_portfolio(titulos.as_array().unwrap(), cob.as_array().unwrap(), &[]).unwrap();
        let cs = &lista[0].cobrancas;
        assert_eq!((cs[0].automatica, cs[0].emitido), (true, Some(d(2026, 11, 24))));
        assert_eq!((cs[1].automatica, cs[1].emitido), (false, None), "emissão vazia vira None (protege)");
    }

    #[test]
    fn live_cadence_titulos_do_30d_e_assinatura() {
        let mut pago = titulo("PAGO", d(2026, 9, 1));
        pago.pago = true;
        let mut outro = titulo("OUTRO", d(2026, 9, 2));
        outro.quitado_em_outro = true;
        let c = proc_(7, CNPJ, vec![titulo("B", d(2026, 11, 24)), titulo("A", d(2026, 10, 1)), pago, outro, titulo("FUTURO", d(2026, 11, 25))]);
        let r = um(c.clone());
        assert_eq!(r.stage.as_deref(), Some("30d"));
        assert_eq!(r.titulos_lines, vec!["DP - A - 01/10/2026".to_string(), "DP - B - 24/11/2026".to_string()], "todos os vencidos em aberto (>= 1 dia), sem pagos nem vincendos");
        let sig = r.signature.clone();
        assert_eq!(sig, titles_signature(&r.titulos_lines));
        // Já enviado para a mesma assinatura: não repete.
        let mut enviados = HashSet::new();
        enviados.insert((7i64, "30d".to_string(), sig.clone()));
        let r2 = evaluate_candidates(&[c.clone()], hoje(), &vps_limpa(CNPJ), &HashSet::new(), &enviados, &HashMap::new(), 0).remove(0);
        assert_eq!(r2.blocked.as_deref(), Some("ja_enviado"));
        // Recebeu 15d para a mesma assinatura: 30d ainda é permitido uma vez.
        let mut so15 = HashSet::new();
        so15.insert((7i64, "15d".to_string(), sig.clone()));
        let r3 = evaluate_candidates(&[c.clone()], hoje(), &vps_limpa(CNPJ), &HashSet::new(), &so15, &HashMap::new(), 0).remove(0);
        assert_eq!(r3.stage.as_deref(), Some("30d"));
        // Título novo muda a assinatura: reavalia.
        let mut c2 = c.clone();
        c2.titulos.push(titulo("C", d(2026, 11, 20)));
        let r4 = evaluate_candidates(&[c2], hoje(), &vps_limpa(CNPJ), &HashSet::new(), &enviados, &HashMap::new(), 0).remove(0);
        assert_eq!(r4.stage.as_deref(), Some("30d"));
        assert_ne!(r4.signature, sig);
        // Nenhum vencido em aberto: já pago.
        let mut so_pago = titulo("X", d(2026, 9, 1));
        so_pago.pago = true;
        assert_eq!(um(proc_(8, CNPJ, vec![so_pago])).blocked.as_deref(), Some("ja_pago"));
    }

    #[test]
    fn live_cadence_um_processo_por_cnpj_e_intervalo_de_7_dias() {
        let p15 = proc_(1, CNPJ, vec![titulo("A", d(2026, 11, 1))]);
        let p30 = proc_(2, CNPJ, vec![titulo("B", d(2026, 10, 1))]);
        let p30b = proc_(3, CNPJ, vec![titulo("C", d(2026, 10, 10))]);
        let r = avaliar(&[p15.clone(), p30.clone(), p30b.clone()], &vps_limpa(CNPJ));
        let enviar: Vec<i64> = r.iter().filter(|x| x.blocked.is_none()).map(|x| x.processo).collect();
        assert_eq!(enviar, vec![2], "30d antes de 15d, o mais antigo primeiro");
        assert!(r.iter().filter(|x| x.processo != 2).all(|x| x.blocked.as_deref() == Some("cnpj_outro_processo")));
        let mut recentes = HashMap::new();
        recentes.insert(CNPJ.to_string(), d(2026, 11, 20));
        let r = evaluate_candidates(&[p30.clone()], hoje(), &vps_limpa(CNPJ), &HashSet::new(), &HashSet::new(), &recentes, 0);
        assert_eq!(r[0].blocked.as_deref(), Some("cnpj_intervalo"), "outro processo do CNPJ há 5 dias");
        recentes.insert(CNPJ.to_string(), d(2026, 11, 18));
        let r = evaluate_candidates(&[p30], hoje(), &vps_limpa(CNPJ), &HashSet::new(), &HashSet::new(), &recentes, 0);
        assert_eq!(r[0].stage.as_deref(), Some("30d"), "7 dias depois libera");
    }

    #[test]
    fn limite_de_atraso_do_30d_segura_so_quem_passou_dele() {
        // Hoje é 25/11: vencido em 19/10 tem 37 dias, em 18/10 tem 38.
        let com = |venc: NaiveDate, limite: i64| evaluate_candidates(&[proc_(1, CNPJ, vec![titulo("A", venc)])], hoje(), &vps_limpa(CNPJ),
            &HashSet::new(), &HashSet::new(), &HashMap::new(), limite).remove(0);
        assert_eq!(com(d(2026, 10, 19), 37).stage.as_deref(), Some("30d"), "no limite ainda sai");
        assert_eq!(com(d(2026, 10, 18), 37).blocked.as_deref(), Some("atraso_acima_do_limite"));
        assert_eq!(com(d(2025, 1, 1), 0).stage.as_deref(), Some("30d"), "0 = sem limite, como antes");
        assert_eq!(com(d(2026, 11, 5), 37).stage.as_deref(), Some("15d"), "não mexe no de 15 dias");
        // O processo velho não ocupa a vez do outro processo do mesmo CNPJ que está no prazo.
        let r = evaluate_candidates(&[proc_(1, CNPJ, vec![titulo("A", d(2026, 6, 1))]), proc_(2, CNPJ, vec![titulo("B", d(2026, 10, 25))])],
            hoje(), &vps_limpa(CNPJ), &HashSet::new(), &HashSet::new(), &HashMap::new(), 37);
        assert_eq!(r[0].blocked.as_deref(), Some("atraso_acima_do_limite"));
        assert_eq!(r[1].stage.as_deref(), Some("30d"));
        // Configuração: 0 ou a partir de 30.
        let cfg = |n: i64| LiveCadenceConfig { max_atraso_30d: n, ..Default::default() };
        // Configuração gravada antes desta opção: sem limite.
        let mut antiga = serde_json::to_value(cfg(37)).unwrap();
        assert_eq!(antiga.as_object_mut().unwrap().remove("maxAtraso30d"), Some(serde_json::json!(37)));
        assert_eq!(serde_json::from_value::<LiveCadenceConfig>(antiga).unwrap().max_atraso_30d, 0);
        assert!(validate_config(&cfg(0)).is_ok() && validate_config(&cfg(30)).is_ok() && validate_config(&cfg(37)).is_ok());
        assert!(validate_config(&cfg(29)).is_err() && validate_config(&cfg(-1)).is_err());
    }

    #[test]
    fn live_cadence_supressao_por_telefone_e_por_cnpj() {
        let c = proc_(1, CNPJ, vec![titulo("A", d(2026, 10, 1))]);
        let tel1 = format!("55{}", FONE1);
        let tel2 = format!("55{}", FONE2);
        // optout no telefone 1: escolhe o telefone 2.
        let mut vps = vps_limpa(CNPJ);
        vps.get_mut(CNPJ).unwrap().telefones.insert(tel1.clone(), VpsPhoneFlags { optout: true, ..Default::default() });
        let r = avaliar(&[c.clone()], &vps).remove(0);
        assert_eq!((r.stage.as_deref(), r.phone.as_deref()), (Some("30d"), Some(tel2.as_str())));
        // optout local (qualquer empresa) também só descarta o telefone.
        let mut locais = HashSet::new();
        locais.insert(crate::db::Database::opt_out_key(&tel1));
        let r = evaluate_candidates(&[c.clone()], hoje(), &vps_limpa(CNPJ), &locais, &HashSet::new(), &HashMap::new(), 0).remove(0);
        assert_eq!(r.phone.as_deref(), Some(tel2.as_str()));
        // Os dois em optout: bloqueia o processo.
        let mut vps2 = vps.clone();
        vps2.get_mut(CNPJ).unwrap().telefones.insert(tel2.clone(), VpsPhoneFlags { optout: true, ..Default::default() });
        assert_eq!(avaliar(&[c.clone()], &vps2)[0].blocked.as_deref(), Some("optout_telefone"));
        // arquivada ou conversa ativa em um telefone: CNPJ inteiro.
        for (flags, motivo) in [
            (VpsPhoneFlags { arquivada: true, ..Default::default() }, "arquivada"),
            (VpsPhoneFlags { conversa_ativa: true, ..Default::default() }, "conversa_ativa"),
            (VpsPhoneFlags { aguardando_humano: true, ..Default::default() }, "aguardando_humano"),
        ] {
            let mut v = vps_limpa(CNPJ);
            v.get_mut(CNPJ).unwrap().telefones.insert(tel1.clone(), flags);
            assert_eq!(avaliar(&[c.clone()], &v)[0].blocked.as_deref(), Some(motivo));
        }
        let mut v = vps_limpa(CNPJ);
        v.get_mut(CNPJ).unwrap().cnpj_suprimido = true;
        v.get_mut(CNPJ).unwrap().motivos_cnpj = vec!["conversa_ativa".into()];
        assert_eq!(avaliar(&[c.clone()], &v)[0].blocked.as_deref(), Some("conversa_ativa"));
        // CNPJ sem resposta da VPS: fail-closed.
        assert_eq!(avaliar(&[c.clone()], &HashMap::new())[0].blocked.as_deref(), Some("vps_sem_resposta"));
        // Sem celular válido.
        let mut fixo = c.clone();
        fixo.telefones = vec!["7533334444".into()];
        assert_eq!(avaliar(&[fixo], &vps_limpa(CNPJ))[0].blocked.as_deref(), Some("sem_telefone_valido"));
    }

    fn linhas() -> Vec<String> {
        vec!["DP - Q.C - 1234/56789 - 01/09/2026".to_string(), "DP - 1002 - 01/10/2026".to_string()]
    }

    #[test]
    fn live_cadence_30d_bloco_juridico_travado() {
        let ok = build_locked_30d_message(DEFAULT_TEMPLATE_30D, "EMPRESA TESTE LTDA", "00.000.000/0001-00", 123, &linhas(), Some("Agradecemos a atenção."), 0).unwrap();
        assert!(ok.contains("Prezado(a) EMPRESA TESTE LTDA - 00.000.000/0001-00\n\nProcesso: 123"));
        assert!(ok.contains("seguintes títulos:\n\nDP - Q.C - 1234/56789 - 01/09/2026\nDP - 1002 - 01/10/2026\n\nO prazo final"));
        assert!(ok.starts_with("Aviso de Negativação e Protesto\n\nPrezado(a) EMPRESA TESTE LTDA"));
        assert!(ok.ends_with("Agradecemos a atenção."));
        assert!(!ok.contains("SAIR"));
        verify_30d_invariants(&ok, "EMPRESA TESTE LTDA", "00.000.000/0001-00", 123, &linhas()).unwrap();
        // IA tentando mexer: fechamento com número, taxa, marcador, link -> fallback determinístico.
        for ruim in ["Prazo de 24h.", "Sem taxa de emissão do boleto.", "Olá [NOME].", "Veja wa.me/5575", "Pague o PIX hoje.", "Linha 1\nLinha 2"] {
            let t = build_locked_30d_message(DEFAULT_TEMPLATE_30D, "EMPRESA TESTE LTDA", "00.000.000/0001-00", 123, &linhas(), Some(ruim), 0).unwrap();
            assert!(!t.contains(ruim), "{}", ruim);
            verify_30d_invariants(&t, "EMPRESA TESTE LTDA", "00.000.000/0001-00", 123, &linhas()).unwrap();
        }
        // Qualquer caractere do bloco alterado: rejeita.
        let alterados = [
            ok.replace("00.000.000/0001-00", "00.000.000/0001-01"),
            ok.replace("Processo: 123", "Processo: 124"),
            ok.replace("1234/56789", "1234/56780"),
            ok.replace("48h", "72h"),
            ok.replace("(SPC/Serasa)", "(SPC)"),
            ok.replace("protesto em cartório", "protesto"),
            ok.replace("01/10/2026", "02/10/2026"),
            format!("{}\nTaxa de emissão do boleto: R$ 3,00", ok),
            format!("{}\n[NOME]", ok),
            ok.replacen("\n\nPrezado(a)", "\n\nAtenção importante.\n\nPrezado(a)", 1),
            ok.replacen("Protesto\n\nPrezado(a)", "Protesto Prezado(a)", 1),
            ok.replace("\n\n", "  "),
            ok.replace("\n\nAgradecemos a atenção.", "\nAgradecemos a atenção."),
            ok.replace("DP - 1002 - 01/10/2026", ""),
        ];
        for t in alterados.iter() {
            assert!(verify_30d_invariants(t, "EMPRESA TESTE LTDA", "00.000.000/0001-00", 123, &linhas()).is_err(), "{}", t);
        }
        // Modelo sem o bloco jurídico ou com marcador sem valor: erro (não envia).
        assert!(build_locked_30d_message("Oi [EMPRESA]", "EMPRESA TESTE LTDA", "00.000.000/0001-00", 123, &linhas(), None, 0).is_err());
        assert!(build_locked_30d_message(DEFAULT_TEMPLATE_30D, "", "00.000.000/0001-00", 123, &linhas(), None, 0).is_err(), "campo vazio");
        assert!(build_locked_30d_message(DEFAULT_TEMPLATE_30D, "EMPRESA TESTE LTDA", "00.000.000/0001-00", 123, &[], None, 0).is_err(), "sem títulos");
        assert!(locked_30d_template_ok(DEFAULT_TEMPLATE_30D));
        assert!(!locked_30d_template_ok(&DEFAULT_TEMPLATE_30D.replace("48h", "72h")));
        // Variação determinística muda entre processos sem tocar no bloco.
        let v: HashSet<String> = (0..12u64).map(|s| build_locked_30d_message(DEFAULT_TEMPLATE_30D, "E", "1", 1, &linhas(), None, s).unwrap()).collect();
        assert!(v.len() >= 2);
    }

    #[test]
    fn live_cadence_15d_mantem_fatos_e_nao_tem_sair() {
        assert!(!DEFAULT_TEMPLATE_15D.contains("SAIR") && !DEFAULT_TEMPLATE_30D.contains("SAIR"));
        let base = build_15d_message(DEFAULT_TEMPLATE_15D, "EMPRESA", None).unwrap();
        assert_eq!(base, DEFAULT_TEMPLATE_15D);
        let boa = "Olá! Sua fatura está VENCIDA. Faça o pagamento agora.\nApós a quitação e baixa dos valores, o sistema da TECNOPONTO será liberado.\nSe já regularizou, envie o comprovante de pagamento para as baixas.";
        assert_eq!(build_15d_message(DEFAULT_TEMPLATE_15D, "EMPRESA", Some(boa)).unwrap(), boa);
        for ruim in [
            "Sua fatura venceu, pague R$ 100,00 hoje. TECNOPONTO. comprovante",
            "Fatura vencida. TECNOPONTO liberado. Envie o comprovante. Taxa de emissão zero.",
            "Fatura vencida, sistema TECNOPONTO.",
            "Fatura vencida [NOME], TECNOPONTO, comprovante",
        ] {
            assert_eq!(build_15d_message(DEFAULT_TEMPLATE_15D, "EMPRESA", Some(ruim)).unwrap(), DEFAULT_TEMPLATE_15D, "{}", ruim);
        }
        assert!(build_15d_message("Oi [CAMPO_SEM_ORIGEM]", "EMPRESA", None).is_err());
        assert_eq!(build_15d_message("Prezado(a) [EMPRESA], fatura vencida.", "EMPRESA X", None).unwrap(), "Prezado(a) EMPRESA X, fatura vencida.");
    }

    #[test]
    fn live_cadence_sql_somente_leitura_da_carteira_da_marcela() {
        let sql = query_marcela_portfolio_sql(MARCELA_CREDOR, MARCELA_COBRADOR);
        assert!(sql.contains("p.CodCliente=598") && sql.contains("p.CodCobrador=151"));
        assert!(sql.contains("IN (1,3,9,25,48)"));
        for proibido in ["insert ", "update ", "delete ", "drop ", "exec ", "merge "] {
            assert!(!sql.to_lowercase().contains(proibido), "{}", proibido);
        }
        let cob = query_charges_sql(&[1, 2]);
        assert!(cob.contains("IN (1,2)") && !cob.to_lowercase().contains("update "));
        let tel = query_phones_sql(&[10, 20]);
        assert!(tel.contains("IN (10,20)") && tel.contains("DtaCancelado IS NULL"));
        assert!(query_charges_sql(&[]).is_empty() && query_phones_sql(&[]).is_empty());
    }

    #[test]
    fn live_cadence_parse_da_carteira() {
        let titulos = serde_json::json!([
            {"Processo": 1, "Devedor": 10, "Situacao": 48, "Empresa": "EMPRESA A", "Cnpj": "00.000.000/0001-00", "Especie": "DP ", "Titulo": "Q.C - 1", "Vencimento": "2026-10-01", "Encerrado": 0, "Recebido": 0, "Hoje": "2026-11-25"},
            {"Processo": 1, "Devedor": 10, "Situacao": 48, "Empresa": "EMPRESA A", "Cnpj": "00.000.000/0001-00", "Especie": "DP", "Titulo": "2", "Vencimento": "2026-10-02T00:00:00", "Encerrado": 1, "Recebido": 0, "Hoje": "2026-11-25"}
        ]);
        let cob = serde_json::json!([{"Processo": 1, "QtdParcelas": 1, "Vencimento": "2026-11-01", "Recebido": 0, "Cancelado": 0}]);
        let tel = serde_json::json!([{"Devedor": 10, "Fone": "75988052539"}, {"Devedor": 10, "Fone": "75988052539"}]);
        let (hoje_srv, lista) = parse_portfolio(titulos.as_array().unwrap(), cob.as_array().unwrap(), tel.as_array().unwrap()).unwrap();
        assert_eq!(hoje_srv, d(2026, 11, 25));
        assert_eq!(lista.len(), 1);
        let c = &lista[0];
        assert_eq!((c.processo, c.cnpj.as_str(), c.titulos.len(), c.telefones.len()), (1, "00000000000100", 2, 1));
        assert_eq!(c.titulos[0].especie, "DP");
        assert!(c.titulos[1].quitado_em_outro);
        assert_eq!(c.cobrancas.len(), 1);
        // Linha sem data válida: erro (fail-closed), não ignora.
        let ruim = serde_json::json!([{"Processo": 1, "Devedor": 10, "Situacao": 48, "Empresa": "E", "Cnpj": "1", "Especie": "DP", "Titulo": "1", "Vencimento": "ontem", "Encerrado": 0, "Recebido": 0, "Hoje": "2026-11-25"}]);
        assert!(parse_portfolio(ruim.as_array().unwrap(), &[], &[]).is_err());
    }

    #[test]
    fn live_cadence_resposta_da_vps_fail_closed() {
        let pedidos = vec![CNPJ.to_string()];
        let ok = serde_json::json!({"ok": true, "janela_dias": 7, "resultados": {CNPJ: {
            "cnpj_suprimido": false, "motivos_cnpj": [], "ultimo_evento_em": null,
            "telefones": {"5575988052539": {"optout": true, "arquivada": false, "conversa_ativa": false, "aguardando_humano": false}}}}});
        let m = parse_vps_response(200, &ok, &pedidos).unwrap();
        assert!(m[CNPJ].telefones["5575988052539"].optout);
        assert!(!m[CNPJ].cnpj_suprimido);
        assert!(parse_vps_response(503, &ok, &pedidos).is_err());
        assert!(parse_vps_response(200, &serde_json::json!({"ok": false}), &pedidos).is_err());
        assert!(parse_vps_response(200, &serde_json::json!({"ok": true, "resultados": {}}), &pedidos).is_err(), "documento pedido sem resposta");
        assert!(parse_vps_response(200, &serde_json::json!({"ok": true, "resultados": {CNPJ: {"telefones": {}}}}), &pedidos).is_err(), "sem cnpj_suprimido");
    }
}

#[cfg(test)]
mod worker_tests {
    use super::*;
    use chrono::NaiveDate;

    fn banco(nome: &str) -> Database {
        let path = std::env::temp_dir().join(format!("esfera_regua_ciclo_{}_{}.db", nome, std::process::id()));
        let _ = std::fs::remove_file(&path);
        Database::init(path.to_string_lossy().as_ref()).unwrap()
    }

    fn hoje() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 11, 25).unwrap()
    }

    fn candidato(processo: i64, cnpj: &str, venc: NaiveDate) -> KonfiansaProcessCandidate {
        KonfiansaProcessCandidate {
            processo,
            devedor: processo,
            situacao: 48,
            empresa: "EMPRESA TESTE LTDA".into(),
            cnpj: cnpj.into(),
            titulos: vec![KonfiansaTitle { titulo: format!("T{}", processo), especie: "DP".into(), vencimento: venc, pago: false, quitado_em_outro: false }],
            cobrancas: vec![],
            telefones: vec!["75988052539".into()],
        }
    }

    fn vps(docs: &[&str]) -> HashMap<String, VpsSuppressionResult> {
        docs.iter().map(|d| (d.to_string(), VpsSuppressionResult::default())).collect()
    }

    #[test]
    fn live_cadence_rbac_so_master_e_gestor() {
        assert!(can_manage_cadence("master"));
        assert!(can_manage_cadence("gestor"));
        assert!(!can_manage_cadence("colaborador"));
        assert!(!can_manage_cadence(""));
        assert!(!can_manage_cadence("Gestor"), "papel exato");
    }

    #[test]
    fn live_cadence_validacao_da_configuracao() {
        let mut c = LiveCadenceConfig::default();
        validate_config(&c).unwrap();
        c.mode_30d = "talvez".into();
        assert!(validate_config(&c).is_err());
        c.mode_30d = "auto".into();
        c.template_30d = DEFAULT_TEMPLATE_30D.replace("[TITULOS]", "");
        assert!(validate_config(&c).is_err(), "não remove marcador do bloco jurídico");
        c.template_30d = DEFAULT_TEMPLATE_30D.replace("Agradecemos sua compreensão.", "Atenciosamente.");
        validate_config(&c).unwrap();
        c.template_15d = "Fatura vencida, taxa de emissão de boleto.".into();
        assert!(validate_config(&c).is_err());
        c.template_15d = "Fatura [SEM_ORIGEM] vencida.".into();
        assert!(validate_config(&c).is_err());
        c.template_15d = DEFAULT_TEMPLATE_15D.into();
        c.enabled = true;
        c.dry_run = false;
        assert!(validate_config(&c).is_err(), "envio real sem celular");
        c.device_ids = vec!["ESF-1".into()];
        validate_config(&c).unwrap();
    }

    #[test]
    fn live_cadence_status_inicial_por_modo() {
        assert_eq!(initial_item_status("30d", true, "auto"), "dry_run");
        assert_eq!(initial_item_status("15d", true, "confirm"), "dry_run");
        assert_eq!(initial_item_status("30d", false, "confirm"), "pending_approval");
        assert_eq!(initial_item_status("30d", false, "auto"), "approved");
        assert_eq!(initial_item_status("15d", false, "confirm"), "approved");
        assert_eq!(fmt_document("00000000000100"), "00.000.000/0001-00");
        assert_eq!(fmt_document("12345678909"), "123.456.789-09");
    }

    #[test]
    fn live_cadence_lote_da_vps_agrupa_por_documento() {
        let mut a = candidato(1, "00000000000100", hoje());
        a.telefones = vec!["75988052539".into(), "7533334444".into()];
        let mut b = candidato(2, "00.000.000/0001-00", hoje());
        b.telefones = vec!["75988050000".into(), "75988052539".into()];
        let sem = candidato(3, "", hoje());
        let itens = vps_items_for(&[a, b, sem]);
        assert_eq!(itens, vec![("00000000000100".to_string(), vec!["5575988052539".to_string(), "5575988050000".to_string()])]);
    }

    #[test]
    fn live_cadence_fail_closed_konfiansa_ou_vps_nao_grava_nada() {
        let db = banco("failclosed");
        let cfg = LiveCadenceConfig::default();
        let cands = vec![candidato(1, "00000000000100", NaiveDate::from_ymd_opt(2026, 10, 1).unwrap())];
        assert!(plan_cycle(&db, Err("timeout".into()), Ok(vps(&["00000000000100"])), &cfg, false).is_err());
        assert!(plan_cycle(&db, Ok((hoje(), cands.clone())), Err("HTTP 503".into()), &cfg, false).is_err());
        assert!(db.live_cadence_items(50).is_empty(), "nenhum item na falha");
        let logs = db.live_cadence_logs(10);
        assert!(logs.iter().any(|l| l.event == "konfiansa_indisponivel") && logs.iter().any(|l| l.event == "vps_indisponivel"));
    }

    #[test]
    fn live_cadence_ciclo_simulacao_e_confirmar_lote() {
        let db = banco("ciclo");
        let mut cfg = LiveCadenceConfig::default();
        let cands = vec![
            candidato(1, "00000000000100", NaiveDate::from_ymd_opt(2026, 10, 1).unwrap()),
            candidato(2, "00000000000200", NaiveDate::from_ymd_opt(2026, 11, 5).unwrap()),
            candidato(3, "00000000000300", NaiveDate::from_ymd_opt(2026, 11, 20).unwrap()),
        ];
        let v = vps(&["00000000000100", "00000000000200", "00000000000300"]);
        let rel = plan_cycle(&db, Ok((hoje(), cands.clone())), Ok(v.clone()), &cfg, true).unwrap();
        assert_eq!((rel.candidatos, rel.elegiveis, rel.itens), (3, 2, 2));
        assert_eq!(rel.por_motivo.get("abaixo_15d"), Some(&1));
        assert!(db.live_cadence_items(50).iter().all(|i| i.status == "dry_run"), "simulação nunca aprova");
        // Fora da simulação, Confirmar lote: 30d pendente, 15d aprovado.
        cfg.dry_run = false;
        plan_cycle(&db, Ok((hoje(), cands.clone())), Ok(v.clone()), &cfg, false).unwrap();
        let itens = db.live_cadence_items(50);
        let st = |p: i64| itens.iter().find(|i| i.processo == p).unwrap().status.clone();
        assert_eq!((st(1).as_str(), st(2).as_str()), ("pending_approval", "approved"));
        let carta = &itens.iter().find(|i| i.processo == 1).unwrap().message;
        assert!(carta.contains("Prezado(a) EMPRESA TESTE LTDA - 00.000.000/0001-00") && carta.contains("DP - T1 - 01/10/2026"));
        // Opt-out local do único celular: processo some da fila nova com motivo.
        db.pooled_conn().unwrap().execute("INSERT INTO ESF_OptOut(CompanyId,PhoneDigits,Reason) VALUES(5,?1,'SAIR')", rusqlite::params![Database::opt_out_key("5575988052539")]).unwrap();
        let rel = plan_cycle(&db, Ok((hoje(), cands)), Ok(v), &cfg, false).unwrap();
        assert_eq!(rel.por_motivo.get("optout_telefone"), Some(&2));
        assert_eq!(rel.itens, 0);
    }

    /// Manual: varredura de verdade em simulação (nada é enviado), numa CÓPIA do banco; mostra só contagens.
    /// ESFERA_DB_COPIA=<cópia.db> cargo test --lib regua_previa_ao_vivo -- --ignored --nocapture
    #[tokio::test]
    #[ignore]
    async fn regua_previa_ao_vivo() {
        let path = std::env::var("ESFERA_DB_COPIA").expect("defina ESFERA_DB_COPIA");
        assert!(path.to_lowercase().replace('/', "\\").starts_with("e:\\temp\\"), "use uma cópia em E:\\Temp, nunca o banco do Esfera");
        let db = Arc::new(Database::init(&path).unwrap());
        let rel = run_cycle(db.clone(), true).await.unwrap();
        println!("PREVIA {}", serde_json::to_string(&rel).unwrap());
        let fila = |st: &str| db.live_cadence_items_with_status(st).into_iter().fold(std::collections::BTreeMap::<String, usize>::new(), |mut m, i| { *m.entry(i.stage).or_default() += 1; m });
        println!("FILA aprovados {:?} novos {:?}", fila("approved"), fila("dry_run"));
    }

    #[test]
    fn limite_de_atraso_tira_da_fila_o_aviso_ja_aprovado_e_devolve_se_o_limite_sair() {
        let db = banco("limite_atraso");
        let mut cfg = LiveCadenceConfig { dry_run: false, mode_30d: "auto".into(), ..Default::default() };
        let cands = vec![candidato(1, "00000000000100", NaiveDate::from_ymd_opt(2026, 8, 1).unwrap()), candidato(2, "00000000000200", NaiveDate::from_ymd_opt(2026, 10, 20).unwrap())];
        let v = vps(&["00000000000100", "00000000000200"]);
        let st = |p: i64| db.live_cadence_items(50).into_iter().find(|i| i.processo == p).map(|i| (i.status, i.reason)).unwrap();
        plan_cycle(&db, Ok((hoje(), cands.clone())), Ok(v.clone()), &cfg, false).unwrap();
        assert_eq!((st(1).0.as_str(), st(2).0.as_str()), ("approved", "approved"), "fila acumulada, como a de 09/12");
        cfg.max_atraso_30d = 37;
        plan_cycle(&db, Ok((hoje(), cands.clone())), Ok(v.clone()), &cfg, false).unwrap();
        assert_eq!(st(1), ("fora_da_varredura".to_string(), "atraso_acima_do_limite".to_string()));
        assert_eq!(st(2).0, "approved");
        cfg.max_atraso_30d = 0;
        plan_cycle(&db, Ok((hoje(), cands)), Ok(v), &cfg, false).unwrap();
        assert_eq!(st(1).0, "approved");
    }

    #[test]
    fn varredura_separa_15d_e_30d_e_tira_da_fila_quem_ela_nao_acha_mais() {
        // 03/12: 68 lembretes de 15d "na fila", mas 62 já tinham passado de 30 dias e a varredura
        // não os achava mais como 15d desde 26/11; ficavam aprovados para sempre.
        let db = banco("saiu");
        let mut cfg = LiveCadenceConfig::default();
        cfg.dry_run = false;
        cfg.mode_30d = "auto".into();
        let venc = NaiveDate::from_ymd_opt(2026, 11, 5).unwrap();
        let cands = vec![candidato(1, "00000000000100", venc), candidato(2, "00000000000200", NaiveDate::from_ymd_opt(2026, 10, 1).unwrap())];
        let v = vps(&["00000000000100", "00000000000200"]);
        let rel = plan_cycle(&db, Ok((hoje(), cands.clone())), Ok(v.clone()), &cfg, false).unwrap();
        assert_eq!(rel.por_estagio.get("15d"), Some(&1));
        assert_eq!(rel.por_estagio.get("30d"), Some(&1));
        // Onze dias depois o processo 1 passou de 30 dias: o 15d sai da fila com motivo e entra o 30d.
        let depois = NaiveDate::from_ymd_opt(2026, 12, 6).unwrap();
        let rel = plan_cycle(&db, Ok((depois, cands.clone())), Ok(v.clone()), &cfg, false).unwrap();
        assert_eq!((rel.por_estagio.get("15d"), rel.por_estagio.get("30d")), (None, Some(&2)));
        assert_eq!(rel.fora_da_varredura, 1);
        let itens = db.live_cadence_items(50);
        let item = |p: i64, s: &str| itens.iter().find(|i| i.processo == p && i.stage == s).unwrap().clone();
        assert_eq!((item(1, "15d").status.as_str(), item(1, "15d").reason.as_str()), ("fora_da_varredura", "virou_30d"));
        assert_eq!(item(1, "30d").status, "approved");
        assert_eq!(item(2, "30d").status, "approved", "quem a varredura ainda acha fica na fila");
        let counts = db.live_cadence_stage_counts();
        assert_eq!(counts["15d"].get("approved"), None, "o painel do 15d não conta o item velho");
        // Processo some da carteira (pago): o 30d sai com o motivo da varredura.
        let mut pago = cands.clone();
        pago[1].titulos[0].pago = true;
        plan_cycle(&db, Ok((depois, pago)), Ok(v.clone()), &cfg, false).unwrap();
        let p2 = db.live_cadence_items(50).into_iter().find(|i| i.processo == 2 && i.stage == "30d").unwrap();
        assert_eq!((p2.status.as_str(), p2.reason.as_str()), ("fora_da_varredura", "ja_pago"));
        // Voltou a ser elegível com os mesmos títulos (pagamento estornado): volta para a fila.
        plan_cycle(&db, Ok((depois, cands)), Ok(v), &cfg, false).unwrap();
        let p2 = db.live_cadence_items(50).into_iter().find(|i| i.processo == 2 && i.stage == "30d").unwrap();
        assert_eq!(p2.status, "approved");
    }

    #[test]
    fn varredura_com_falha_nao_tira_nada_da_fila() {
        let db = banco("saiu_falha");
        let mut cfg = LiveCadenceConfig::default();
        cfg.dry_run = false;
        let cands = vec![candidato(1, "00000000000100", NaiveDate::from_ymd_opt(2026, 11, 5).unwrap())];
        plan_cycle(&db, Ok((hoje(), cands)), Ok(vps(&["00000000000100"])), &cfg, false).unwrap();
        assert!(plan_cycle(&db, Ok((hoje(), vec![])), Err("HTTP 503".into()), &cfg, false).is_err());
        assert_eq!(db.live_cadence_items(50)[0].status, "approved");
    }
}

#[cfg(test)]
mod ia_variacao_tests {
    use super::*;
    use crate::db::{Database, LiveCadenceConfig};

    fn decisao(stage: &str, processo: i64) -> CadenceDecision {
        CadenceDecision {
            processo,
            devedor: processo,
            situacao: 48,
            empresa: "EMPRESA TESTE LTDA".into(),
            cnpj: "00000000000100".into(),
            stage: Some(stage.into()),
            phone: Some("5575988052539".into()),
            titulos_lines: vec!["DP - 1001 - 01/09/2026".into(), "DP - 1002 - 01/10/2026".into()],
            signature: format!("sig{}", processo),
            dias_atraso: 40,
            blocked: None,
        }
    }

    fn confere_30d(texto: &str, d: &CadenceDecision) {
        verify_30d_invariants(texto, &d.empresa, &fmt_document(&d.cnpj), d.processo, &d.titulos_lines).unwrap();
        let core = render_30d_core(&d.empresa, &fmt_document(&d.cnpj), d.processo, &d.titulos_lines);
        let corpo = core.strip_prefix(TITULO_30D).unwrap().trim_start();
        assert!(texto.starts_with(TITULO_30D) && texto.contains(corpo), "bloco jurídico intacto: {}", texto);
        let low = texto.to_lowercase();
        assert!(!low.contains("taxa") && !low.contains("emissão") && !low.contains("sair"), "{}", texto);
    }

    #[test]
    fn ia_30d_variacao_valida_entra_so_no_fechamento() {
        let cfg = LiveCadenceConfig::default();
        let d = decisao("30d", 7);
        let ai = CadenceAiVariation { closing: clean_ai_fragment("\"Agradecemos pela atenção dispensada.\""), text_15d: None };
        assert_eq!(ai.closing.as_deref(), Some("Agradecemos pela atenção dispensada."));
        let t = message_for_with_ai(&cfg, &d, &ai).unwrap();
        assert!(t.starts_with("Aviso de Negativação e Protesto\n\nPrezado(a) EMPRESA TESTE LTDA - 00.000.000/0001-00\n\nProcesso: "), "{}", t);
        assert!(t.ends_with("desconsiderar.\n\nAgradecemos pela atenção dispensada."), "{}", t);
        confere_30d(&t, &d);
    }

    #[test]
    fn ia_30d_variacao_rejeitada_cai_no_pre_aprovado() {
        let cfg = LiveCadenceConfig::default();
        let d = decisao("30d", 7);
        let pre = message_for(&cfg, &d).unwrap();
        for (abertura, fechamento) in [
            ("Pague a taxa de emissão hoje.", "Responda SAIR para não receber."),
            ("Prazo de 24h para pagar.", "Acesse www.exemplo.com.br agora."),
            ("Seu nome irá ao Serasa.", "Valor de R$ 350,00 em aberto."),
            ("Mensagem enviada por IA.", "[EMPRESA] agradece."),
            ("Contato: financeiro@exemplo", "Fale com o robô."),
        ] {
            assert!(clean_ai_fragment(abertura).is_none() && clean_ai_fragment(fechamento).is_none(), "{} / {}", abertura, fechamento);
            // Mesmo que a resposta crua chegue até o montador, a trava a descarta.
            let ai = CadenceAiVariation { closing: Some(fechamento.into()), text_15d: None };
            let t = message_for_with_ai(&cfg, &d, &ai).unwrap();
            assert_eq!(t, pre, "fallback pré-aprovado");
            confere_30d(&t, &d);
        }
    }

    #[test]
    fn ia_30d_invariantes_sempre_valem_com_qualquer_resposta() {
        let cfg = LiveCadenceConfig::default();
        let respostas = ["", "Olá.", "Bom dia, tudo bem?", "taxa", "SAIR", "123", "Comunicado importante para a empresa.", "Prezado(a) EMPRESA TESTE LTDA", "Agradecemos.", "Até logo, obrigado pela compreensão e atenção de sempre com nossa equipe!"];
        for p in 1..=8i64 {
            let d = decisao("30d", p);
            for f in respostas {
                let ai = CadenceAiVariation { closing: clean_ai_fragment(f), text_15d: None };
                confere_30d(&message_for_with_ai(&cfg, &d, &ai).unwrap(), &d);
            }
        }
    }

    #[test]
    fn ia_15d_variacao_valida_e_rejeitada() {
        let cfg = LiveCadenceConfig::default();
        let d = decisao("15d", 9);
        let pre = message_for(&cfg, &d).unwrap();
        let boa = "Informamos que sua fatura consta como VENCIDA; aproveite para regularizar agora.\nCom a quitação e a baixa, o sistema da TECNOPONTO será liberado.\nSe já pagou, envie o comprovante de pagamento para a baixa.";
        let v = render_15d_ai(&cfg.template_15d, &d.empresa, boa).unwrap();
        let t = message_for_with_ai(&cfg, &d, &CadenceAiVariation { text_15d: Some(v), ..Default::default() }).unwrap();
        assert_eq!(t, boa);
        for ruim in [
            "Sua fatura está VENCIDA. Sistema da TECNOPONTO liberado após pagamento. Envie o comprovante. Para sair, responda SAIR.",
            "Sua fatura está VENCIDA, há uma taxa de emissão do boleto. Sistema da TECNOPONTO liberado. Envie o comprovante.",
            "Sua fatura está VENCIDA. Envie o comprovante.",
            "Sua fatura de R$ 200 está VENCIDA. Sistema da TECNOPONTO. Envie o comprovante.",
        ] {
            assert!(render_15d_ai(&cfg.template_15d, &d.empresa, ruim).is_none(), "{}", ruim);
            let t = message_for_with_ai(&cfg, &d, &CadenceAiVariation { text_15d: Some(ruim.into()), ..Default::default() }).unwrap();
            assert_eq!(t, pre, "fallback pré-aprovado: {}", ruim);
        }
    }

    #[test]
    fn ia_15d_marcador_do_modelo_precisa_voltar_intacto() {
        let modelo = "Olá [EMPRESA], sua fatura está VENCIDA. Após a quitação o sistema da TECNOPONTO é liberado. Envie o comprovante.";
        let ok = render_15d_ai(modelo, "EMPRESA TESTE LTDA", "Prezados [EMPRESA], a fatura está VENCIDA. Quitando, o sistema da TECNOPONTO é liberado. Mande o comprovante.").unwrap();
        assert!(ok.starts_with("Prezados EMPRESA TESTE LTDA,"), "{}", ok);
        assert!(render_15d_ai(modelo, "EMPRESA TESTE LTDA", "Prezados, a fatura está VENCIDA. Quitando, o sistema da TECNOPONTO é liberado. Mande o comprovante.").is_none());
    }

    #[tokio::test]
    async fn ia_sem_cadeia_nao_inventa_texto() {
        let cfg = LiveCadenceConfig::default();
        assert!(generate_ai_variation(&[], &cfg, &decisao("30d", 3)).await.is_empty());
        assert!(generate_ai_variation(&[], &cfg, &decisao("15d", 3)).await.is_empty());
    }

    #[test]
    fn ia_fragmentos_pre_aprovados_seguem_o_seed() {
        let cfg = LiveCadenceConfig::default();
        for seed in 0..16u64 {
            let f = approved_30d_closing(&cfg.template_30d, seed);
            assert!(valid_ai_fragment(&f), "{}", f);
        }
    }

    #[test]
    fn live_cadence_30d_layout_exato_do_modelo_do_dono_em_8_blocos() {
        let t = build_locked_30d_message(DEFAULT_TEMPLATE_30D, "EMPRESA TESTE LTDA", "00.000.000/0001-00", 123,
            &["DP - 1001 - 01/09/2026".to_string(), "DP - 1002 - 01/10/2026".to_string()], None, 0).unwrap();
        let esperado = [
            "Aviso de Negativação e Protesto",
            "Prezado(a) EMPRESA TESTE LTDA - 00.000.000/0001-00",
            "Processo: 123",
            "Informamos que, diante da inércia quanto às notificações anteriores, será iniciado o processo de inclusão do seu nome nos cadastros restritivos de crédito (SPC/Serasa) e protesto em cartório referente aos seguintes títulos:",
            "DP - 1001 - 01/09/2026\nDP - 1002 - 01/10/2026",
            "O prazo final para evitar as medidas será em até 48h do envio desta notificação. Após este prazo, as providências serão tomadas sem nova comunicação.",
            "Caso o débito já esteja quitado, por gentileza desconsiderar.",
            "Agradecemos sua compreensão.",
        ].join("\n\n");
        assert_eq!(t, esperado);
        assert_eq!(t.split("\n\n").count(), 8);
        assert!(!t.contains("\n\n\n") && !t.contains("SAIR") && !t.to_lowercase().contains("taxa"));
        // Fechamento variado pela IA ou pelo seed: continua com 8 blocos e as mesmas linhas em branco.
        for seed in 0..8u64 {
            for ia in [Some("Agradecemos pela atenção."), None] {
                let v = build_locked_30d_message(DEFAULT_TEMPLATE_30D, "EMPRESA TESTE LTDA", "00.000.000/0001-00", 123, &["DP - Q.C - 1234/56789 - 01/09/2026".to_string()], ia, seed).unwrap();
                assert_eq!(v.split("\n\n").count(), 8, "{}", v);
                assert!(v.starts_with("Aviso de Negativação e Protesto\n\nPrezado(a) "), "{}", v);
            }
        }
        // Bolha única preserva as quebras de linha sem colapsar em espaço.
        assert_eq!(crate::adb_manager::AdbManager::single_bubble_part(&t), vec![t.clone()]);
    }

    #[test]
    fn ia_teste_sintetico_30d_passa_nas_invariantes_e_e_ficticio() {
        let cfg = LiveCadenceConfig::default();
        let d = synthetic_30d_decision();
        assert_eq!(d.phone.as_deref(), Some(TESTE_SINTETICO_FONE));
        assert_eq!(d.empresa, "EMPRESA TESTE LTDA");
        let t = message_for(&cfg, &d).unwrap();
        confere_30d(&t, &d);
        assert_eq!(crate::adb_manager::AdbManager::single_bubble_part(&t).len(), 1, "bolha única");
    }

    #[test]
    fn regua_guarda_a_base_e_varia_so_o_fechamento_no_envio() {
        let path = std::env::temp_dir().join(format!("esfera_regua_ia_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        let cfg = LiveCadenceConfig::default();
        let hoje = NaiveDate::from_ymd_opt(2026, 11, 25).unwrap();
        let cand = KonfiansaProcessCandidate {
            processo: 77, devedor: 77, situacao: 48, empresa: "EMPRESA TESTE LTDA".into(), cnpj: "00000000000100".into(),
            titulos: vec![KonfiansaTitle { titulo: "T77".into(), especie: "DP".into(), vencimento: NaiveDate::from_ymd_opt(2026, 9, 1).unwrap(), pago: false, quitado_em_outro: false }],
            cobrancas: vec![], telefones: vec!["75988052539".into()],
        };
        let vps: HashMap<String, VpsSuppressionResult> = [("00000000000100".to_string(), VpsSuppressionResult::default())].into_iter().collect();
        let rel = plan_cycle(&db, Ok((hoje, vec![cand])), Ok(vps), &cfg, true).unwrap();
        assert_eq!(rel.itens, 1);
        let item = db.live_cadence_items(10).into_iter().next().unwrap();
        assert_eq!(approved_message_with_variation(&item, &CadenceAiVariation::default()).unwrap(), item.message);
        let ai = CadenceAiVariation { closing: Some("Agradecemos pela atenção.".into()), text_15d: None };
        let variado = approved_message_with_variation(&item, &ai).unwrap();
        let (bloco, _) = item.message.rsplit_once("\n\n").unwrap();
        assert_eq!(variado, format!("{bloco}\n\nAgradecemos pela atenção."));
        let invalido = CadenceAiVariation { closing: Some("Pague R$ 50.".into()), text_15d: None };
        assert_eq!(approved_message_with_variation(&item, &invalido).unwrap(), item.message);
        let mut lembrete = item;
        lembrete.stage = "15d".into();
        lembrete.message = DEFAULT_TEMPLATE_15D.into();
        let variado = "Sua fatura está vencida. Após a quitação, o sistema da TECNOPONTO será liberado. Se já pagou, envie o comprovante.";
        let ai = CadenceAiVariation { text_15d: Some(variado.into()), ..Default::default() };
        assert_eq!(approved_message_with_variation(&lembrete, &ai).unwrap(), variado);
        lembrete.message.push_str("\n\nResponda SAIR para cancelar.");
        assert_eq!(approved_message_with_variation(&lembrete, &ai).unwrap(), lembrete.message);
        drop(db);
        let _ = std::fs::remove_file(path);
    }
}


#[cfg(test)]
mod posse_rodizio_tests {
    //! Item 67: escolha do aparelho da régua (posse, rodízio, offline, negociador).
    use super::*;

    fn cel(id: i32) -> CadenceDeviceCandidate {
        CadenceDeviceCandidate {
            device_id: id, device_number: id, name: format!("Celular {}", id), online: true, blocked: None, wait_seconds: 0,
            in_use_by_negotiator: false, negotiator_owned: false, negotiator_recent_human: false, load_today: 0,
        }
    }

    fn quatro() -> Vec<CadenceDeviceCandidate> {
        vec![cel(4), cel(7), cel(10), cel(22)]
    }

    fn escolhido(c: &DeviceChoice) -> i32 {
        match c {
            DeviceChoice::Posse { device_id, .. } | DeviceChoice::Rodizio { device_id } | DeviceChoice::Aguardar { device_id, .. } => *device_id,
            DeviceChoice::Nenhum { motivo } => panic!("nenhum aparelho: {}", motivo),
        }
    }

    #[test]
    fn regua_posse_conversa_vence_ultimo_envio_e_rodizio() {
        let cands = quatro();
        let posse = DebtorPosse { conversation_device: Some(10), last_send_device: Some(7) };
        assert_eq!(choose_cadence_device(&cands, &posse, Some(4)), DeviceChoice::Posse { device_id: 10, motivo: "conversa com o devedor" });
        let so_envio = DebtorPosse { conversation_device: None, last_send_device: Some(7) };
        assert_eq!(choose_cadence_device(&cands, &so_envio, None), DeviceChoice::Posse { device_id: 7, motivo: "último envio ao devedor" });
        // A posse vence mesmo com carga maior que os outros.
        let mut carregado = quatro();
        carregado[1].load_today = 50;
        assert_eq!(escolhido(&choose_cadence_device(&carregado, &so_envio, None)), 7);
    }

    #[test]
    fn regua_posse_fora_da_selecao_ou_offline_cai_no_rodizio() {
        // Aparelho 99 tem a posse mas não foi escolhido na tela (não está em `cands`).
        let posse = DebtorPosse { conversation_device: Some(99), last_send_device: None };
        assert!(matches!(choose_cadence_device(&quatro(), &posse, None), DeviceChoice::Rodizio { .. }));
        // Posse offline: rodízio entre os online, nunca o offline.
        let mut cands = quatro();
        cands[2].online = false;
        let posse = DebtorPosse { conversation_device: Some(10), last_send_device: None };
        for last in [None, Some(4), Some(7), Some(22)] {
            assert_ne!(escolhido(&choose_cadence_device(&cands, &posse, last)), 10);
        }
        // Conversa offline, mas o aparelho do último envio está online: vai pelo do último envio.
        let posse = DebtorPosse { conversation_device: Some(10), last_send_device: Some(22) };
        assert_eq!(choose_cadence_device(&cands, &posse, None), DeviceChoice::Posse { device_id: 22, motivo: "último envio ao devedor" });
    }

    #[test]
    fn regua_posse_com_espera_curta_aguarda_e_longa_ou_travada_segue_rodizio() {
        let posse = DebtorPosse { conversation_device: Some(7), last_send_device: None };
        let mut cands = quatro();
        cands[1].wait_seconds = 240;
        assert_eq!(choose_cadence_device(&cands, &posse, None), DeviceChoice::Aguardar { device_id: 7, seconds: 240 });
        cands[1].wait_seconds = POSSE_ESPERA_MAX_SEGUNDOS + 1;
        assert!(matches!(choose_cadence_device(&cands, &posse, None), DeviceChoice::Rodizio { device_id } if device_id != 7));
        cands[1].wait_seconds = 0;
        cands[1].blocked = Some("chip banido no cadastro".into());
        assert!(matches!(choose_cadence_device(&cands, &posse, None), DeviceChoice::Rodizio { device_id } if device_id != 7));
    }

    #[test]
    fn regua_rodizio_justo_entre_4_aparelhos() {
        // 12 avisos sem posse: cada um dos 4 recebe 3, revezando em ordem.
        let mut cands = quatro();
        let mut last = None;
        let mut ordem = Vec::new();
        for _ in 0..12 {
            let id = match choose_cadence_device(&cands, &DebtorPosse::default(), last) {
                DeviceChoice::Rodizio { device_id } => device_id,
                outro => panic!("esperava rodízio: {:?}", outro),
            };
            cands.iter_mut().find(|c| c.device_id == id).unwrap().load_today += 1;
            last = Some(id);
            ordem.push(id);
        }
        assert_eq!(&ordem[..4], &[4, 7, 10, 22]);
        for id in [4, 7, 10, 22] {
            assert_eq!(ordem.iter().filter(|&&x| x == id).count(), 3, "aparelho {} fora do justo: {:?}", id, ordem);
        }
        // Quem já mandou mais hoje (ex.: depois de reiniciar o app) fica para depois.
        let mut cands = quatro();
        cands[0].load_today = 5;
        cands[1].load_today = 2;
        cands[2].load_today = 2;
        cands[3].load_today = 9;
        assert_eq!(choose_cadence_device(&cands, &DebtorPosse::default(), None), DeviceChoice::Rodizio { device_id: 7 });
        assert_eq!(choose_cadence_device(&cands, &DebtorPosse::default(), Some(7)), DeviceChoice::Rodizio { device_id: 10 });
    }

    #[test]
    fn regua_rodizio_respeita_limite_e_antiban_de_cada_um() {
        let mut cands = quatro();
        cands[0].wait_seconds = 3600; // limite do chip
        cands[1].blocked = Some("rede pausada: vazamento".into());
        cands[2].wait_seconds = 200; // descanso do chip
        assert_eq!(choose_cadence_device(&cands, &DebtorPosse::default(), None), DeviceChoice::Rodizio { device_id: 22 });
        cands[3].online = false;
        match choose_cadence_device(&cands, &DebtorPosse::default(), None) {
            DeviceChoice::Nenhum { motivo } => {
                assert!(motivo.contains("Celular 22: offline") && motivo.contains("rede pausada") && motivo.contains("espera 200 s"), "{}", motivo);
            }
            outro => panic!("esperava nenhum: {:?}", outro),
        }
        assert!(matches!(choose_cadence_device(&[], &DebtorPosse::default(), None), DeviceChoice::Nenhum { .. }));
    }

    #[test]
    fn regua_aparelho_de_negociador_nunca_e_usado() {
        // Negociador usando o aparelho agora: fora, mesmo com a posse do devedor.
        let mut cands = quatro();
        cands[0].in_use_by_negotiator = true;
        let posse = DebtorPosse { conversation_device: Some(4), last_send_device: Some(4) };
        for last in [None, Some(4), Some(7), Some(10), Some(22)] {
            assert_ne!(escolhido(&choose_cadence_device(&cands, &posse, last)), 4);
        }
        // Aparelho do negociador com conversa humana recente: fora.
        let mut cands = quatro();
        cands[1].negotiator_owned = true;
        cands[1].negotiator_recent_human = true;
        let posse = DebtorPosse { conversation_device: Some(7), last_send_device: None };
        for last in [None, Some(4), Some(10), Some(22)] {
            assert_ne!(escolhido(&choose_cadence_device(&cands, &posse, last)), 7);
        }
        // Aparelho vinculado sem conversa recente e escolhido na tela: pode entrar no rodízio.
        let mut cands = vec![cel(7)];
        cands[0].negotiator_owned = true;
        assert_eq!(choose_cadence_device(&cands, &DebtorPosse::default(), None), DeviceChoice::Rodizio { device_id: 7 });
        // Só aparelhos proibidos: nenhum, com o motivo.
        cands[0].in_use_by_negotiator = true;
        assert!(matches!(choose_cadence_device(&cands, &DebtorPosse::default(), None), DeviceChoice::Nenhum { motivo } if motivo.contains("em uso por negociador")));
    }

    #[test]
    fn regua_supressao_bloqueia_antes_de_qualquer_aparelho() {
        // Conversa ativa ou opt-out na VPS (rota /internal/esfera/supressoes): a decisão sai
        // bloqueada e nunca chega à escolha do aparelho, mesmo com aparelho da posse pronto.
        const CNPJ: &str = "12345678000190";
        let hoje = NaiveDate::from_ymd_opt(2026, 11, 26).unwrap();
        let c = KonfiansaProcessCandidate {
            processo: 77, devedor: 77, situacao: 48, empresa: "EMPRESA TESTE LTDA".into(), cnpj: CNPJ.into(),
            titulos: vec![KonfiansaTitle { titulo: "T77".into(), especie: "DP".into(), vencimento: NaiveDate::from_ymd_opt(2026, 10, 1).unwrap(), pago: false, quitado_em_outro: false }],
            cobrancas: vec![], telefones: vec!["75988052539".into()],
        };
        let mut vps: HashMap<String, VpsSuppressionResult> = HashMap::new();
        let mut r = VpsSuppressionResult::default();
        r.cnpj_suprimido = true;
        r.motivos_cnpj = vec!["conversa_ativa".into()];
        vps.insert(CNPJ.into(), r);
        let d = evaluate_candidates(&[c.clone()], hoje, &vps, &HashSet::new(), &HashSet::new(), &HashMap::new(), 0).remove(0);
        assert_eq!(d.blocked.as_deref(), Some("conversa_ativa"));
        let mut r = VpsSuppressionResult::default();
        r.telefones.insert("5575988052539".into(), VpsPhoneFlags { optout: true, ..Default::default() });
        vps.insert(CNPJ.into(), r);
        let d = evaluate_candidates(&[c], hoje, &vps, &HashSet::new(), &HashSet::new(), &HashMap::new(), 0).remove(0);
        assert!(d.blocked.is_some(), "opt-out do único telefone bloqueia");
    }
}

#[cfg(test)]
mod ordem_de_envio_tests {
    use super::interleave_by_stage;
    use crate::db::LiveCadenceItem;

    fn it(id: i64, stage: &str) -> LiveCadenceItem {
        LiveCadenceItem { item_id: id, processo: id, situacao: 0, cnpj: String::new(), empresa: String::new(), stage: stage.into(), phone: String::new(),
            titulos: vec![], signature: String::new(), message: String::new(), status: "approved".into(), reason: String::new(),
            created_at: String::new(), updated_at: String::new(), sent_at: None }
    }

    #[test]
    fn quinze_dias_nao_espera_atras_de_todos_os_30d() {
        let mut fila: Vec<_> = (1..=124).map(|i| it(i, "30d")).collect();
        fila.extend((200..203).map(|i| it(i, "15d")));
        let ordem: Vec<_> = interleave_by_stage(fila.clone(), Some("30d")).into_iter().map(|i| (i.item_id, i.stage)).take(4).collect();
        assert_eq!(ordem, vec![(200, "15d".into()), (1, "30d".into()), (201, "15d".into()), (2, "30d".into())]);
        // Último enviado foi 15d: a vez é do 30d; sem histórico, o estágio mais antigo começa.
        assert_eq!(interleave_by_stage(fila.clone(), Some("15d"))[0].item_id, 1);
        assert_eq!(interleave_by_stage(fila.clone(), None)[0].item_id, 1);
        // Ninguém some nem repete.
        assert_eq!(interleave_by_stage(fila, None).len(), 127);
    }

    #[test]
    fn um_estagio_so_mantem_a_ordem() {
        let fila: Vec<_> = (1..=5).map(|i| it(i, "30d")).collect();
        let ids: Vec<_> = interleave_by_stage(fila, Some("15d")).into_iter().map(|i| i.item_id).collect();
        assert_eq!(ids, vec![1, 2, 3, 4, 5]);
    }
}

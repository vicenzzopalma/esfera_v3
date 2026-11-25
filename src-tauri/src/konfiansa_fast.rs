// ============================================================
// Esfera v3 — Konfiansa "quase-API" para Campanhas (konfiansa_fast.rs)
//
// Puxa a carteira de um cobrador (padrão: Marcela, CodCobrador 151) direto do Konfiansa para a
// importação de contatos da campanha, com latência mínima:
//   1. Ponte quente: o KonfiansaBridge.exe roda em `--serve` e mantém a conexão WCF autenticada
//      aberta (PING a cada minuto parado, reconexão automática, encerra após 15 min sem uso).
//      Se o modo quente falhar, cai na ponte fria de sempre (um processo por consulta).
//   2. Consulta única somente leitura (um SELECT em lote, sem N+1) que já traz títulos vencidos em
//      aberto, acordo vivo, pagamento recente e os celulares ordenados por qualificação.
//   3. Cache em memória de 60 s (por cobrador/credor), invalidado pelo "Atualizar agora".
//
// Regras fixas (falham fechado): Acordo (situação 3 ou acordo/parcelamento vivo) e Aguardando
// Retorno do Credor (situações 12 e 46) nunca entram, nem processo sem título vencido em aberto,
// nem situação encerrada (quitado, devolução, baixado...). Opt-out descarta só o telefone e pega o
// próximo celular qualificado. A supressão da VPS (conversa ativa/arquivada/aguardando humano na
// Marcela) usa o mesmo cliente da Régua Ao Vivo; VPS sem resposta = ninguém entra.
//
// Códigos conferidos no Konfiansa em 25/11/2026 (ProcessoSituacao):
//   3 Acordo · 12 Aguardando Retorno do Credor · 46 AGUARDANDO RETORNO CREDOR.
// ============================================================

use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::NaiveDate;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::live_cadence::{fmt_document, normalize_mobile, VpsSuppressionResult};

/// Cobradora Marcela (Processo.CodCobrador).
pub const COBRADOR_MARCELA: i64 = 151;
/// Situação "Acordo".
pub const SITUACOES_ACORDO: [i64; 1] = [3];
/// "Aguardando Retorno do Credor" (12) e "AGUARDANDO RETORNO CREDOR" (46).
pub const SITUACOES_AGUARDANDO_CREDOR: [i64; 2] = [12, 46];
/// Situações encerradas que nem saem do SQL: devolução, quitado, pagamento direto, suspenso,
/// empresa baixada/fechada, LGPD, golpe/fraude, sem interesse, baixado, óbito, cobrança indevida,
/// ajuizado, não localizado.
pub const SITUACOES_ENCERRADAS: [i64; 19] = [2, 5, 11, 14, 17, 18, 22, 26, 27, 28, 35, 40, 45, 50, 51, 52, 53, 54, 60];
/// Validade do cache da carteira (e da resposta da VPS).
pub const CACHE_TTL: Duration = Duration::from_secs(60);
/// Janela de conversa recente consultada na VPS (a mesma da Régua Ao Vivo).
const JANELA_VPS_DIAS: u32 = crate::live_cadence::JANELA_CONVERSA_DIAS;

// ------------------------------------------------------------------
// Tipos
// ------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct RawTitle {
    pub especie: String,
    pub titulo: String,
    pub vencimento: NaiveDate,
}

/// Processo como veio do Konfiansa (só títulos vencidos em aberto).
#[derive(Debug, Clone, PartialEq)]
pub struct RawProcess {
    pub processo: i64,
    pub devedor: i64,
    pub credor: i64,
    pub situacao: i64,
    pub situacao_nome: String,
    pub empresa: String,
    /// Só dígitos.
    pub cnpj: String,
    pub titulos: Vec<RawTitle>,
    /// Boleto/PIX recebido nos últimos 30 dias (aguardando baixa).
    pub pago_recente: bool,
    /// Proposta parcelada ou boleto de acordo vivo (não cancelado).
    pub acordo_ativo: bool,
    /// Celulares ativos, qualificados primeiro.
    pub telefones: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct RawPortfolio {
    pub hoje: NaiveDate,
    pub processos: Vec<RawProcess>,
    /// Tempo da consulta no Konfiansa.
    pub query_ms: u64,
    /// "quente" (ponte persistente) ou "frio" (um processo por consulta).
    pub modo: String,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
pub struct FetchOptions {
    pub cobrador: i64,
    pub credor: Option<i64>,
    pub exclude_situacoes: Vec<i64>,
    pub min_dias_atraso: Option<i64>,
    pub max_dias_atraso: Option<i64>,
    pub check_vps: bool,
    pub force_refresh: bool,
}

/// Contato no formato de `import_campaign_contacts` (nome, telefone, documento e colunas).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FastContact {
    pub phone: String,
    pub name: String,
    pub document: String,
    #[serde(rename = "extraFields")]
    pub extra_fields: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PortfolioItem {
    pub cod_processo: i64,
    pub situacao_codigo: i64,
    pub situacao_nome: String,
    pub credor_codigo: i64,
    pub empresa: String,
    pub cnpj_cpf: String,
    /// Melhor celular qualificado fora de opt-out.
    pub telefone: Option<String>,
    pub todos_telefones: Vec<String>,
    /// Celulares descartados por opt-out/sem WhatsApp (local ou VPS).
    pub telefones_optout: usize,
    pub dias_atraso_max: i64,
    pub qtd_titulos_abertos: usize,
    pub titulos_texto: String,
    pub vencimento_mais_antigo: String,
    /// None = entra na campanha.
    pub motivo_exclusao: Option<String>,
    pub contato: Option<FastContact>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct PortfolioStats {
    pub total_processos: usize,
    pub elegiveis: usize,
    pub excluidos_acordo: usize,
    pub excluidos_aguardando_credor: usize,
    pub excluidos_situacao: usize,
    pub excluidos_pago_recente: usize,
    pub excluidos_fora_da_faixa: usize,
    pub excluidos_sem_telefone: usize,
    pub excluidos_optout: usize,
    pub excluidos_vps: usize,
    pub excluidos_telefone_repetido: usize,
    pub vps_consultada: bool,
    pub vps_erro: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SituacaoResumo {
    pub codigo: i64,
    pub nome: String,
    pub quantidade: usize,
    /// Acordo e Aguardando Retorno do Credor: fora sempre.
    pub bloqueada: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PortfolioResult {
    pub items: Vec<PortfolioItem>,
    pub stats: PortfolioStats,
    /// Tempo total do pedido (cache + filtros + VPS).
    pub latency_ms: u64,
    /// Tempo da consulta no Konfiansa que gerou o cache.
    pub query_ms: u64,
    pub cached: bool,
    pub cache_age_ms: u64,
    pub modo: String,
    pub hoje: String,
    pub situacoes_disponiveis: Vec<SituacaoResumo>,
}

// ------------------------------------------------------------------
// Situações
// ------------------------------------------------------------------

fn norm(s: &str) -> String {
    crate::body_vars::normalize_var_key(s)
}

/// Acordo pelo código ou pelo nome exato ("Quebra de Acordo" NÃO é acordo).
pub fn is_acordo(codigo: i64, nome: &str) -> bool {
    SITUACOES_ACORDO.contains(&codigo) || norm(nome) == "acordo"
}

/// Aguardando Retorno do Credor pelo código ou pelo nome (as duas grafias do Konfiansa).
pub fn is_aguardando_credor(codigo: i64, nome: &str) -> bool {
    let n = norm(nome);
    SITUACOES_AGUARDANDO_CREDOR.contains(&codigo) || (n.contains("aguardando retorno") && n.contains("credor"))
}

// ------------------------------------------------------------------
// SQL (somente leitura) e leitura das linhas
// ------------------------------------------------------------------

fn join_ids(ids: &[i64]) -> String {
    ids.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(",")
}

/// Uma consulta só: processos do cobrador fora das situações encerradas, uma linha por título
/// vencido em aberto (sem recebimento, não encerrado), com acordo vivo, pagamento recente e os
/// celulares agregados. `OPTION (HASH JOIN)`: sem ela o plano degringola (58 s contra ~0,3 s).
pub fn portfolio_sql(cobrador: i64, credor: Option<i64>) -> String {
    let credor = credor.map(|c| format!(" AND p.CodCliente={}", c)).unwrap_or_default();
    format!(
        "WITH P AS (SELECT p.CodProcesso, p.CodDevedor, p.CodCliente, p.CodProcessoSituacao FROM Processo p \
         WHERE p.CodCobrador={cobrador}{credor} AND p.CodProcessoSituacao NOT IN ({encerradas})), \
         T AS (SELECT t.CodProcesso, t.CodEspecie, t.CodTitulo, t.DtaVencimento FROM ProcessoTitulo t JOIN P ON P.CodProcesso=t.CodProcesso \
         WHERE t.DtaVencimento IS NOT NULL AND t.DtaVencimento < CAST(GETDATE() AS date) AND t.DtaEncerrado IS NULL AND t.TipEncerrado IS NULL \
         AND NOT EXISTS (SELECT 1 FROM ProcessoRecebimentoTitulo r WHERE r.CodProcesso=t.CodProcesso AND r.CodTitulo=t.CodTitulo AND ISNULL(r.CodParcela,'')=ISNULL(t.CodParcela,''))), \
         B AS (SELECT b.CodProcesso, \
         MAX(CASE WHEN b.DtaRecebido >= DATEADD(day,-30,CAST(GETDATE() AS date)) THEN 1 ELSE 0 END) AS PagoRecente, \
         MAX(CASE WHEN b.DtaRecebido IS NULL AND (ISNULL(pp.QtdParcela,1)>1 OR b.DtaVencimento >= CAST(GETDATE() AS date)) THEN 1 ELSE 0 END) AS AcordoBoleto \
         FROM Boleto b JOIN P ON P.CodProcesso=b.CodProcesso \
         LEFT JOIN ProcessoPropostaParcela ppp ON ppp.CodProcesso=b.CodProcesso AND ppp.CodBoleto=b.CodBoleto \
         LEFT JOIN ProcessoProposta pp ON pp.CodProcesso=ppp.CodProcesso AND pp.CodProcessoProposta=ppp.CodProcessoProposta \
         WHERE ISNULL(b.CodCancelado,0)=0 AND pp.DtaCancelado IS NULL AND b.DtaVencimento >= DATEADD(day,-365,CAST(GETDATE() AS date)) GROUP BY b.CodProcesso), \
         A AS (SELECT DISTINCT pa.CodProcesso FROM ProcessoProposta pa JOIN P ON P.CodProcesso=pa.CodProcesso \
         JOIN ProcessoPropostaParcela x ON x.CodProcesso=pa.CodProcesso AND x.CodProcessoProposta=pa.CodProcessoProposta \
         WHERE pa.DtaCancelado IS NULL AND ISNULL(pa.TipPropostaAcordo,0)=1 AND ISNULL(pa.QtdParcela,1)>1 AND x.DtaVencimento >= CAST(GETDATE() AS date)), \
         F AS (SELECT f.CodCliente, STRING_AGG(ISNULL(f.NumDDD,'')+ISNULL(f.NumTelefone,''),';') WITHIN GROUP \
         (ORDER BY CASE WHEN ISNULL(f.CodContatoQualificacao,0)>0 THEN 0 ELSE 1 END, f.CodContatoQualificacao DESC, f.DtaCadastro DESC) AS Fones \
         FROM ClienteTelefone f WHERE f.CodCliente IN (SELECT CodDevedor FROM P) AND f.DtaCancelado IS NULL AND f.TipTelefone=1 GROUP BY f.CodCliente) \
         SELECT P.CodProcesso AS Processo, P.CodDevedor AS Devedor, P.CodCliente AS Credor, P.CodProcessoSituacao AS Situacao, \
         ISNULL(s.DesProcessoSituacao,'') AS SituacaoNome, ISNULL(c.NomCliente,'') AS Empresa, ISNULL(c.NumCpfCnpj,'') AS Cnpj, \
         ISNULL(T.CodEspecie,'') AS Especie, ISNULL(T.CodTitulo,'') AS Titulo, CONVERT(varchar(10),T.DtaVencimento,23) AS Vencimento, \
         CONVERT(varchar(10),CAST(GETDATE() AS date),23) AS Hoje, ISNULL(B.PagoRecente,0) AS PagoRecente, \
         CASE WHEN ISNULL(B.AcordoBoleto,0)=1 OR A.CodProcesso IS NOT NULL THEN 1 ELSE 0 END AS AcordoAtivo, ISNULL(F.Fones,'') AS Fones \
         FROM P JOIN T ON T.CodProcesso=P.CodProcesso JOIN Cliente c ON c.CodCliente=P.CodDevedor \
         LEFT JOIN ProcessoSituacao s ON s.CodProcessoSituacao=P.CodProcessoSituacao LEFT JOIN B ON B.CodProcesso=P.CodProcesso \
         LEFT JOIN A ON A.CodProcesso=P.CodProcesso LEFT JOIN F ON F.CodCliente=P.CodDevedor \
         ORDER BY P.CodProcesso, T.DtaVencimento OPTION (HASH JOIN)",
        cobrador = cobrador,
        credor = credor,
        encerradas = join_ids(&SITUACOES_ENCERRADAS),
    )
}

fn digits(s: &str) -> String {
    s.chars().filter(|c| c.is_ascii_digit()).collect()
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

fn v_flag(r: &Value, k: &str) -> Result<bool, String> {
    v_i64(r, k).map(|n| n != 0).ok_or_else(|| format!("Konfiansa devolveu {} ilegível.", k))
}

/// Agrupa as linhas (uma por título) em processos. Linha ilegível = erro (falha fechada).
pub fn parse_rows(rows: &[Value]) -> Result<(NaiveDate, Vec<RawProcess>), String> {
    let mut hoje: Option<NaiveDate> = None;
    let mut ordem: Vec<i64> = Vec::new();
    let mut por: HashMap<i64, RawProcess> = HashMap::new();
    for r in rows {
        let processo = v_i64(r, "Processo").ok_or("Konfiansa devolveu processo inválido.")?;
        hoje.get_or_insert(v_date(r, "Hoje")?);
        if !por.contains_key(&processo) {
            let telefones = v_str(r, "Fones").split(';').map(digits).filter(|f| !f.is_empty())
                .fold(Vec::<String>::new(), |mut acc, f| { if !acc.contains(&f) { acc.push(f); } acc });
            ordem.push(processo);
            por.insert(processo, RawProcess {
                processo,
                devedor: v_i64(r, "Devedor").unwrap_or(0),
                credor: v_i64(r, "Credor").unwrap_or(0),
                situacao: v_i64(r, "Situacao").ok_or("Konfiansa devolveu situação inválida.")?,
                situacao_nome: v_str(r, "SituacaoNome"),
                empresa: v_str(r, "Empresa"),
                cnpj: digits(&v_str(r, "Cnpj")),
                titulos: vec![],
                pago_recente: v_flag(r, "PagoRecente")?,
                acordo_ativo: v_flag(r, "AcordoAtivo")?,
                telefones,
            });
        }
        let p = por.get_mut(&processo).expect("processo");
        p.titulos.push(RawTitle { especie: v_str(r, "Especie"), titulo: v_str(r, "Titulo"), vencimento: v_date(r, "Vencimento")? });
    }
    let out = ordem.into_iter().map(|p| por.remove(&p).expect("processo")).collect();
    Ok((hoje.unwrap_or_else(|| chrono::Local::now().date_naive()), out))
}

// ------------------------------------------------------------------
// Filtros, telefone e contato da campanha
// ------------------------------------------------------------------

/// Celulares válidos (55 + DDD + 9), sem repetir, na ordem do cadastro.
pub fn valid_mobiles(telefones: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for t in telefones {
        if let Some(m) = normalize_mobile(t) {
            if !out.contains(&m) { out.push(m); }
        }
    }
    out
}

/// Primeiro celular que não está em opt-out; devolve também quantos foram descartados antes dele.
pub fn pick_phone(mobiles: &[String], is_optout: &dyn Fn(&str) -> bool) -> (Option<String>, usize) {
    let descartados = mobiles.iter().filter(|m| is_optout(m)).count();
    (mobiles.iter().find(|m| !is_optout(m)).cloned(), descartados)
}

/// Colunas da campanha, nos nomes que o Identificador de Corpo reconhece ([EMPRESA], [CNPJ],
/// [PROCESSO], [TITULOS], [VENCIMENTO], [DIAS ATRASO], [SITUACAO]).
pub fn extra_fields_for(p: &RawProcess, titulos_texto: &str, vencimento: &str, dias: i64) -> BTreeMap<String, String> {
    let mut m = BTreeMap::new();
    m.insert("EMPRESA".to_string(), p.empresa.trim().to_string());
    m.insert("CNPJ".to_string(), fmt_document(&p.cnpj));
    m.insert("PROCESSO".to_string(), p.processo.to_string());
    m.insert("TITULOS".to_string(), titulos_texto.to_string());
    m.insert("VENCIMENTO".to_string(), vencimento.to_string());
    m.insert("DIAS_ATRASO".to_string(), dias.to_string());
    m.insert("SITUACAO".to_string(), p.situacao_nome.trim().to_string());
    m.retain(|_, v| !v.trim().is_empty());
    m
}

/// O que sai da primeira fase (antes da VPS): o item montado e os celulares ainda utilizáveis.
struct Pre {
    item: PortfolioItem,
    mobiles_livres: Vec<String>,
}

fn pre_evaluate(p: &RawProcess, hoje: NaiveDate, opts: &FetchOptions, is_local_optout: &dyn Fn(&str) -> bool) -> Pre {
    let mut titulos: Vec<&RawTitle> = p.titulos.iter().collect();
    titulos.sort_by(|a, b| (a.vencimento, a.titulo.as_str()).cmp(&(b.vencimento, b.titulo.as_str())));
    let linhas: Vec<String> = titulos.iter()
        .map(|t| format!("{} - {} - {}", t.especie.trim(), t.titulo.trim(), t.vencimento.format("%d/%m/%Y")))
        .collect();
    let mais_antigo = titulos.first().map(|t| t.vencimento);
    let dias = mais_antigo.map(|d| (hoje - d).num_days()).unwrap_or(0);
    let mobiles = valid_mobiles(&p.telefones);
    let (telefone, optout) = pick_phone(&mobiles, is_local_optout);
    let mut item = PortfolioItem {
        cod_processo: p.processo,
        situacao_codigo: p.situacao,
        situacao_nome: p.situacao_nome.clone(),
        credor_codigo: p.credor,
        empresa: p.empresa.clone(),
        cnpj_cpf: fmt_document(&p.cnpj),
        telefone,
        todos_telefones: mobiles.clone(),
        telefones_optout: optout,
        dias_atraso_max: dias,
        qtd_titulos_abertos: titulos.len(),
        titulos_texto: linhas.join("\n"),
        vencimento_mais_antigo: mais_antigo.map(|d| d.format("%d/%m/%Y").to_string()).unwrap_or_default(),
        motivo_exclusao: None,
        contato: None,
    };
    let motivo = if is_acordo(p.situacao, &p.situacao_nome) || p.acordo_ativo {
        Some("acordo")
    } else if is_aguardando_credor(p.situacao, &p.situacao_nome) {
        Some("aguardando_credor")
    } else if SITUACOES_ENCERRADAS.contains(&p.situacao) || opts.exclude_situacoes.contains(&p.situacao) {
        Some("situacao_excluida")
    } else if titulos.is_empty() || dias <= 0 {
        Some("sem_titulo_vencido")
    } else if p.pago_recente {
        Some("pago_recente")
    } else if opts.min_dias_atraso.is_some_and(|m| dias < m) || opts.max_dias_atraso.is_some_and(|m| dias > m) {
        Some("fora_da_faixa")
    } else if mobiles.is_empty() {
        Some("sem_telefone")
    } else if item.telefone.is_none() {
        Some("optout")
    } else {
        None
    };
    item.motivo_exclusao = motivo.map(str::to_string);
    if motivo.is_some() { item.telefone = None; }
    let mobiles_livres = if motivo.is_none() { mobiles.into_iter().filter(|m| !is_local_optout(m)).collect() } else { vec![] };
    Pre { item, mobiles_livres }
}

/// Documentos e celulares a consultar na VPS (só de quem passou na primeira fase).
pub fn vps_request_items(raw: &RawPortfolio, opts: &FetchOptions, is_local_optout: &dyn Fn(&str) -> bool) -> Vec<(String, Vec<String>)> {
    let mut por_doc: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for p in &raw.processos {
        let pre = pre_evaluate(p, raw.hoje, opts, is_local_optout);
        if pre.item.motivo_exclusao.is_some() || p.cnpj.is_empty() { continue; }
        let tels = por_doc.entry(p.cnpj.clone()).or_default();
        for m in pre.mobiles_livres {
            if !tels.contains(&m) { tels.push(m); }
        }
    }
    por_doc.into_iter().collect()
}

/// Aplica as regras e monta itens + estatísticas. `vps`: None = toggle desligado; Some(Err) = VPS
/// sem resposta (falha fechada: ninguém entra).
pub fn build_view(
    raw: &RawPortfolio,
    opts: &FetchOptions,
    is_local_optout: &dyn Fn(&str) -> bool,
    vps: Option<Result<&HashMap<String, VpsSuppressionResult>, &str>>,
) -> (Vec<PortfolioItem>, PortfolioStats) {
    let key = crate::db::Database::opt_out_key;
    let mut stats = PortfolioStats { total_processos: raw.processos.len(), vps_consultada: vps.is_some(), ..Default::default() };
    if let Some(Err(e)) = &vps { stats.vps_erro = Some(e.to_string()); }
    let mut items: Vec<(PortfolioItem, Option<&RawProcess>)> = Vec::with_capacity(raw.processos.len());
    for p in &raw.processos {
        let Pre { mut item, mobiles_livres } = pre_evaluate(p, raw.hoje, opts, is_local_optout);
        if item.motivo_exclusao.is_none() {
            match &vps {
                None => {}
                Some(Err(_)) => item.motivo_exclusao = Some("vps_indisponivel".into()),
                Some(Ok(map)) => match map.get(&p.cnpj) {
                    // Documento sem resposta da VPS: não entra.
                    None => item.motivo_exclusao = Some("vps_indisponivel".into()),
                    Some(res) => {
                        let travado = res.cnpj_suprimido
                            || res.telefones.values().any(|f| f.conversa_ativa || f.aguardando_humano || f.arquivada);
                        if travado {
                            item.motivo_exclusao = Some("vps_conversa".into());
                        } else {
                            let optout_vps = |t: &str| res.telefones.iter().any(|(k, f)| f.optout && key(k) == key(t));
                            let livres: Vec<String> = mobiles_livres.into_iter().filter(|m| !optout_vps(m)).collect();
                            item.telefones_optout = item.todos_telefones.len() - livres.len();
                            match livres.first() {
                                Some(t) => item.telefone = Some(t.clone()),
                                None => item.motivo_exclusao = Some("optout".into()),
                            }
                        }
                    }
                },
            }
            if item.motivo_exclusao.is_some() { item.telefone = None; }
        }
        let elegivel = item.motivo_exclusao.is_none();
        items.push((item, elegivel.then_some(p)));
    }
    // Um contato por telefone: fica o processo mais atrasado (empate: o menor número).
    let mut melhor: HashMap<String, usize> = HashMap::new();
    for (i, (it, _)) in items.iter().enumerate() {
        let Some(t) = it.telefone.as_deref() else { continue };
        let k = key(t);
        match melhor.get(&k) {
            Some(&j) if (items[j].0.dias_atraso_max, -items[j].0.cod_processo) >= (it.dias_atraso_max, -it.cod_processo) => {}
            _ => { melhor.insert(k, i); }
        }
    }
    let mut out = Vec::with_capacity(items.len());
    for (i, (mut it, raw_p)) in items.into_iter().enumerate() {
        if let Some(t) = it.telefone.clone() {
            if melhor.get(&key(&t)) != Some(&i) {
                it.motivo_exclusao = Some("telefone_repetido".into());
                it.telefone = None;
            } else if let Some(p) = raw_p {
                let campos = extra_fields_for(p, &it.titulos_texto, &it.vencimento_mais_antigo, it.dias_atraso_max);
                it.contato = Some(FastContact { phone: t, name: p.empresa.trim().to_string(), document: p.cnpj.clone(), extra_fields: campos });
            }
        }
        match it.motivo_exclusao.as_deref() {
            None => stats.elegiveis += 1,
            Some("acordo") => stats.excluidos_acordo += 1,
            Some("aguardando_credor") => stats.excluidos_aguardando_credor += 1,
            Some("situacao_excluida") | Some("sem_titulo_vencido") => stats.excluidos_situacao += 1,
            Some("pago_recente") => stats.excluidos_pago_recente += 1,
            Some("fora_da_faixa") => stats.excluidos_fora_da_faixa += 1,
            Some("sem_telefone") => stats.excluidos_sem_telefone += 1,
            Some("optout") => stats.excluidos_optout += 1,
            Some("vps_conversa") | Some("vps_indisponivel") => stats.excluidos_vps += 1,
            Some("telefone_repetido") => stats.excluidos_telefone_repetido += 1,
            Some(_) => {}
        }
        out.push(it);
    }
    (out, stats)
}

/// Situações presentes na carteira, com contagem e a marca das que nunca entram.
pub fn situacoes_resumo(raw: &RawPortfolio) -> Vec<SituacaoResumo> {
    let mut m: BTreeMap<i64, SituacaoResumo> = BTreeMap::new();
    for p in &raw.processos {
        m.entry(p.situacao)
            .or_insert_with(|| SituacaoResumo {
                codigo: p.situacao,
                nome: p.situacao_nome.clone(),
                quantidade: 0,
                bloqueada: is_acordo(p.situacao, &p.situacao_nome) || is_aguardando_credor(p.situacao, &p.situacao_nome),
            })
            .quantidade += 1;
    }
    m.into_values().collect()
}

// ------------------------------------------------------------------
// Cache de curta duração
// ------------------------------------------------------------------

/// Cache com validade fixa; `now` é injetado para os testes.
pub struct TtlCache<K, V> {
    ttl: Duration,
    map: HashMap<K, (Instant, V)>,
}

impl<K: std::hash::Hash + Eq, V: Clone> TtlCache<K, V> {
    pub fn new(ttl: Duration) -> Self {
        Self { ttl, map: HashMap::new() }
    }
    /// Valor ainda válido e a idade dele.
    pub fn get(&self, k: &K, now: Instant) -> Option<(V, Duration)> {
        let (t, v) = self.map.get(k)?;
        let age = now.saturating_duration_since(*t);
        (age < self.ttl).then(|| (v.clone(), age))
    }
    pub fn put(&mut self, k: K, v: V, now: Instant) {
        self.map.retain(|_, (t, _)| now.saturating_duration_since(*t) < self.ttl);
        self.map.insert(k, (now, v));
    }
    pub fn invalidate(&mut self, k: &K) {
        self.map.remove(k);
    }
}

type PortfolioKey = (i64, Option<i64>);

/// Cache (ou consulta) da carteira. `force` invalida antes. Pedidos simultâneos esperam a mesma
/// consulta (o segundo já pega do cache). Devolve (carteira, veio do cache, idade).
pub fn cached_or_fetch(
    cache: &Mutex<TtlCache<PortfolioKey, Arc<RawPortfolio>>>,
    fetch_lock: &Mutex<()>,
    key: PortfolioKey,
    force: bool,
    now: impl Fn() -> Instant,
    fetch: impl FnOnce() -> Result<RawPortfolio, String>,
) -> Result<(Arc<RawPortfolio>, bool, Duration), String> {
    if force {
        cache.lock().unwrap_or_else(|e| e.into_inner()).invalidate(&key);
    } else if let Some((v, age)) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(&key, now()) {
        return Ok((v, true, age));
    }
    let _uma = fetch_lock.lock().unwrap_or_else(|e| e.into_inner());
    // Outro pedido pode ter acabado de buscar enquanto este esperava.
    if let Some((v, age)) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(&key, now()) {
        return Ok((v, true, age));
    }
    let v = Arc::new(fetch()?);
    cache.lock().unwrap_or_else(|e| e.into_inner()).put(key, v.clone(), now());
    Ok((v, false, Duration::ZERO))
}

static PORTFOLIO_CACHE: std::sync::LazyLock<Mutex<TtlCache<PortfolioKey, Arc<RawPortfolio>>>> =
    std::sync::LazyLock::new(|| Mutex::new(TtlCache::new(CACHE_TTL)));
static FETCH_LOCK: Mutex<()> = Mutex::new(());
/// Resposta da VPS por documento + celulares consultados.
static VPS_CACHE: std::sync::LazyLock<Mutex<TtlCache<String, VpsSuppressionResult>>> =
    std::sync::LazyLock::new(|| Mutex::new(TtlCache::new(CACHE_TTL)));

// ------------------------------------------------------------------
// Ponte quente (KonfiansaBridge.exe --serve)
// ------------------------------------------------------------------

struct Worker {
    child: std::process::Child,
    stdin: std::process::ChildStdin,
    rx: Receiver<String>,
    /// Último pedido do usuário (desliga após 15 min parado).
    last_used: Instant,
    /// Última conversa com a ponte, incluindo PING.
    last_io: Instant,
}

impl Worker {
    fn request(&mut self, line: &str, timeout: Duration) -> Result<Value, String> {
        self.stdin.write_all(line.as_bytes()).and_then(|_| self.stdin.write_all(b"\n")).and_then(|_| self.stdin.flush())
            .map_err(|_| "ponte do Konfiansa fechou".to_string())?;
        let resp = self.rx.recv_timeout(timeout).map_err(|_| "ponte do Konfiansa sem resposta".to_string())?;
        self.last_io = Instant::now();
        serde_json::from_str::<Value>(&resp).map_err(|_| "resposta ilegível da ponte do Konfiansa".to_string())
    }

    fn stop(mut self) {
        let _ = self.stdin.write_all(b"QUIT\n");
        let _ = self.stdin.flush();
        std::thread::sleep(Duration::from_millis(200));
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

static WORKER: Mutex<Option<Worker>> = Mutex::new(None);
const QUERY_TIMEOUT: Duration = Duration::from_secs(90);
const PING_IDLE: Duration = Duration::from_secs(60);
const SHUTDOWN_IDLE: Duration = Duration::from_secs(15 * 60);

/// Cópia da ponte só para o modo quente: o processo aberto trava o .exe, e a ponte fria (ou outra
/// versão do Esfera) precisa poder recompilar o KonfiansaBridge.exe a qualquer momento.
fn serve_exe() -> Result<std::path::PathBuf, String> {
    let exe = crate::konfiansa_history::ensure_bridge()?;
    let copia = crate::konfiansa_history::bridge_dir().join("KonfiansaBridgeServe.exe");
    let igual = std::fs::read(&copia).ok().is_some_and(|c| std::fs::read(&exe).ok().as_deref() == Some(c.as_slice()));
    if !igual {
        std::fs::copy(&exe, &copia).map_err(|e| format!("cópia da ponte quente do Konfiansa: {}", e))?;
    }
    Ok(copia)
}

fn spawn_worker() -> Result<Worker, String> {
    use std::process::Stdio;
    let cfg = crate::config::load_config();
    if cfg.konfiansa_win_user.trim().is_empty() || cfg.konfiansa_win_pass.is_empty() || cfg.konfiansa_logon.trim().is_empty() {
        return Err("Credenciais do Konfiansa não configuradas (konfiansa_win_user, konfiansa_win_pass, konfiansa_logon).".into());
    }
    let exe = serve_exe()?;
    let mut child = crate::adb_manager::create_cmd(&exe)
        .arg("--serve")
        .env("KONFIANSA_WIN_USER", cfg.konfiansa_win_user.trim())
        .env("KONFIANSA_WIN_PASS", &cfg.konfiansa_win_pass)
        .env("KONFIANSA_LOGON", cfg.konfiansa_logon.trim())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("ponte do Konfiansa: {}", e))?;
    let stdin = child.stdin.take().ok_or("ponte do Konfiansa sem entrada")?;
    let stdout = child.stdout.take().ok_or("ponte do Konfiansa sem saída")?;
    let (tx, rx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() { break; }
        }
    });
    let ready = rx.recv_timeout(Duration::from_secs(60)).map_err(|_| "ponte do Konfiansa não abriu a conexão".to_string());
    let ready = ready.and_then(|l| serde_json::from_str::<Value>(&l).map_err(|_| "ponte do Konfiansa respondeu errado ao abrir".to_string()));
    match ready {
        Ok(v) if v.get("ok").and_then(Value::as_bool) == Some(true) => {}
        Ok(v) => {
            let _ = child.kill();
            return Err(format!("Konfiansa: {}", v.get("error").and_then(Value::as_str).unwrap_or("falha ao conectar")));
        }
        Err(e) => {
            let _ = child.kill();
            return Err(e);
        }
    }
    start_keepalive();
    let now = Instant::now();
    Ok(Worker { child, stdin, rx, last_used: now, last_io: now })
}

/// Mantém a conexão viva (PING) e desliga a ponte depois de 15 min sem uso.
fn start_keepalive() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        std::thread::spawn(|| loop {
            std::thread::sleep(Duration::from_secs(20));
            let Ok(mut g) = WORKER.try_lock() else { continue };
            let Some(w) = g.as_mut() else { continue };
            if w.last_used.elapsed() >= SHUTDOWN_IDLE {
                if let Some(w) = g.take() { w.stop(); }
            } else if w.last_io.elapsed() >= PING_IDLE {
                let ok = w.request("PING", Duration::from_secs(30)).ok()
                    .and_then(|v| v.get("ok").and_then(Value::as_bool)) == Some(true);
                if !ok {
                    if let Some(w) = g.take() { w.stop(); }
                }
            }
        });
    });
}

/// Consulta pela ponte quente. Queda da ponte: abre outra e repete uma vez. Erro do SQL volta
/// direto (a ponte continua aberta). `Err((msg, true))` = a ponte quente não funcionou.
fn warm_query(sql: &str) -> Result<Vec<Value>, (String, bool)> {
    use base64::Engine;
    let line = base64::engine::general_purpose::STANDARD.encode(sql.as_bytes());
    let mut g = WORKER.lock().unwrap_or_else(|e| e.into_inner());
    let mut last = String::new();
    for _ in 0..2 {
        if g.is_none() {
            *g = Some(spawn_worker().map_err(|e| (e, true))?);
        }
        let w = g.as_mut().expect("ponte");
        w.last_used = Instant::now();
        match w.request(&line, QUERY_TIMEOUT) {
            Ok(v) if v.get("ok").and_then(Value::as_bool) == Some(true) => {
                return v.get("rows").and_then(Value::as_array).cloned().ok_or(("Konfiansa respondeu sem linhas.".into(), false));
            }
            Ok(v) => return Err((format!("Konfiansa: {}", v.get("error").and_then(Value::as_str).unwrap_or("erro")), false)),
            Err(e) => {
                last = e;
                if let Some(w) = g.take() { w.stop(); }
            }
        }
    }
    Err((last, true))
}

/// Consulta somente leitura com a menor latência possível: ponte quente; se ela não abrir, a fria.
pub fn fast_query(sql: &str) -> Result<(Vec<Value>, &'static str), String> {
    match warm_query(sql) {
        Ok(rows) => Ok((rows, "quente")),
        Err((e, false)) => Err(e),
        Err((_, true)) => crate::konfiansa_history::konfiansa_query(sql).map(|r| (r, "frio")),
    }
}

/// Lê a carteira (sem cache).
pub fn fetch_raw(cobrador: i64, credor: Option<i64>) -> Result<RawPortfolio, String> {
    let t0 = Instant::now();
    let (rows, modo) = fast_query(&portfolio_sql(cobrador, credor))?;
    let query_ms = t0.elapsed().as_millis() as u64;
    let (hoje, processos) = parse_rows(&rows)?;
    Ok(RawPortfolio { hoje, processos, query_ms, modo: modo.to_string() })
}

/// Pré-aquece a ponte (abre a conexão) sem consultar nada.
pub fn warmup() -> Result<(), String> {
    let mut g = WORKER.lock().unwrap_or_else(|e| e.into_inner());
    if g.is_none() { *g = Some(spawn_worker()?); }
    Ok(())
}

// ------------------------------------------------------------------
// Fluxo completo (comando Tauri)
// ------------------------------------------------------------------

fn vps_cache_key(doc: &str, tels: &[String]) -> String {
    let mut t = tels.to_vec();
    t.sort();
    format!("{}|{}", doc, t.join(","))
}

/// Supressões da VPS com cache por documento; só os que faltam vão à VPS.
async fn vps_suppressions(itens: Vec<(String, Vec<String>)>, force: bool) -> Result<HashMap<String, VpsSuppressionResult>, String> {
    let now = Instant::now();
    let mut out = HashMap::new();
    let mut faltam = Vec::new();
    {
        let cache = VPS_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        for (doc, tels) in itens {
            match (!force).then(|| cache.get(&vps_cache_key(&doc, &tels), now)).flatten() {
                Some((r, _)) => { out.insert(doc, r); }
                None => faltam.push((doc, tels)),
            }
        }
    }
    if faltam.is_empty() { return Ok(out); }
    let cfg = crate::config::load_config();
    let base = crate::live_cadence::hub_base_url(&cfg.hub_address)?;
    let resp = crate::live_cadence::fetch_vps_suppressions(&base, &cfg.hub_token, JANELA_VPS_DIAS, &faltam).await?;
    let mut cache = VPS_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    for (doc, tels) in &faltam {
        if let Some(r) = resp.get(doc) {
            cache.put(vps_cache_key(doc, tels), r.clone(), now);
            out.insert(doc.clone(), r.clone());
        }
    }
    Ok(out)
}

pub async fn fetch_portfolio(db: Arc<crate::db::Database>, opts: FetchOptions) -> Result<PortfolioResult, String> {
    let t0 = Instant::now();
    let key = (opts.cobrador, opts.credor);
    let force = opts.force_refresh;
    let (raw, cached, age) = tokio::task::spawn_blocking(move || {
        cached_or_fetch(&PORTFOLIO_CACHE, &FETCH_LOCK, key, force, Instant::now, || fetch_raw(key.0, key.1))
    })
    .await
    .map_err(|e| format!("consulta ao Konfiansa: {}", e))??;
    // Opt-out local (qualquer empresa) e números sem WhatsApp, pela chave do descadastro.
    let raw2 = raw.clone();
    let optouts: HashSet<String> = tokio::task::spawn_blocking(move || {
        let mut s = HashSet::new();
        for p in &raw2.processos {
            for m in valid_mobiles(&p.telefones) {
                if db.live_cadence_excluded_phone(&m) { s.insert(crate::db::Database::opt_out_key(&m)); }
            }
        }
        s
    })
    .await
    .map_err(|e| e.to_string())?;
    let is_optout = |t: &str| optouts.contains(&crate::db::Database::opt_out_key(t));
    let vps = if opts.check_vps {
        Some(vps_suppressions(vps_request_items(&raw, &opts, &is_optout), force).await)
    } else {
        None
    };
    let (items, stats) = build_view(&raw, &opts, &is_optout, vps.as_ref().map(|r| r.as_ref().map_err(|e| e.as_str())));
    Ok(PortfolioResult {
        items,
        stats,
        latency_ms: t0.elapsed().as_millis() as u64,
        query_ms: raw.query_ms,
        cached,
        cache_age_ms: age.as_millis() as u64,
        modo: raw.modo.clone(),
        hoje: raw.hoje.format("%d/%m/%Y").to_string(),
        situacoes_disponiveis: situacoes_resumo(&raw),
    })
}

// ------------------------------------------------------------------
// Testes
// ------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live_cadence::VpsPhoneFlags;
    use serde_json::json;

    const CNPJ: &str = "00000000000100";
    const FONE1: &str = "75988052539";
    const FONE2: &str = "75988050000";

    fn d(y: i32, m: u32, dia: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, dia).unwrap()
    }

    fn hoje() -> NaiveDate {
        d(2026, 11, 25)
    }

    fn proc_(processo: i64, situacao: i64, nome: &str, venc: NaiveDate) -> RawProcess {
        RawProcess {
            processo,
            devedor: processo * 10,
            credor: 598,
            situacao,
            situacao_nome: nome.into(),
            empresa: "EMPRESA FICTICIA LTDA".into(),
            cnpj: CNPJ.into(),
            titulos: vec![RawTitle { especie: "DM".into(), titulo: format!("{}-1", processo), vencimento: venc }],
            pago_recente: false,
            acordo_ativo: false,
            telefones: vec![FONE1.into(), FONE2.into()],
        }
    }

    fn carteira(ps: Vec<RawProcess>) -> RawPortfolio {
        RawPortfolio { hoje: hoje(), processos: ps, query_ms: 1, modo: "quente".into() }
    }

    fn opts() -> FetchOptions {
        FetchOptions { cobrador: COBRADOR_MARCELA, ..Default::default() }
    }

    fn nenhum(_: &str) -> bool {
        false
    }

    fn motivo(items: &[PortfolioItem], processo: i64) -> Option<String> {
        items.iter().find(|i| i.cod_processo == processo).unwrap().motivo_exclusao.clone()
    }

    #[test]
    fn konfiansa_fast_codigos_de_acordo_e_aguardando_credor() {
        assert!(is_acordo(3, "Acordo"));
        assert!(is_acordo(999, "ACORDO"));
        assert!(!is_acordo(9, "Quebra de Acordo"));
        assert!(is_aguardando_credor(12, "Aguardando Retorno do Credor"));
        assert!(is_aguardando_credor(46, "AGUARDANDO RETORNO CREDOR"));
        assert!(is_aguardando_credor(777, "Aguardando retorno do credor"));
        assert!(!is_aguardando_credor(48, "EM COBRANÇA"));
    }

    #[test]
    fn konfiansa_fast_exclui_acordo_e_aguardando_retorno_do_credor_sempre() {
        let mut parcelado = proc_(4, 48, "EM COBRANÇA", d(2026, 10, 1));
        parcelado.acordo_ativo = true;
        let ps = vec![
            proc_(1, 3, "Acordo", d(2026, 10, 1)),
            proc_(2, 12, "Aguardando Retorno do Credor", d(2026, 10, 1)),
            proc_(3, 46, "AGUARDANDO RETORNO CREDOR", d(2026, 10, 1)),
            parcelado,
            proc_(5, 9, "Quebra de Acordo", d(2026, 10, 1)),
        ];
        let mut ps = ps;
        ps[4].telefones = vec!["75988051111".into()];
        // Mesmo pedindo para não excluir nada, Acordo e Aguardando continuam fora.
        let (items, st) = build_view(&carteira(ps), &opts(), &nenhum, None);
        assert_eq!(motivo(&items, 1).as_deref(), Some("acordo"));
        assert_eq!(motivo(&items, 2).as_deref(), Some("aguardando_credor"));
        assert_eq!(motivo(&items, 3).as_deref(), Some("aguardando_credor"));
        assert_eq!(motivo(&items, 4).as_deref(), Some("acordo"));
        assert_eq!(motivo(&items, 5), None);
        assert_eq!((st.excluidos_acordo, st.excluidos_aguardando_credor, st.elegiveis), (2, 2, 1));
        assert!(items.iter().filter(|i| i.motivo_exclusao.is_some()).all(|i| i.contato.is_none() && i.telefone.is_none()));
    }

    #[test]
    fn konfiansa_fast_pago_encerrado_situacao_e_faixa() {
        let mut pago = proc_(1, 48, "EM COBRANÇA", d(2026, 10, 1));
        pago.pago_recente = true;
        let mut b = proc_(2, 50, "BAIXADO", d(2026, 10, 1));
        b.telefones = vec!["75988051111".into()];
        let mut c = proc_(3, 25, "COBRANÇA EM ANDAMENTO", d(2026, 11, 20));
        c.telefones = vec!["75988052222".into()];
        let mut e = proc_(4, 1, "Cadastro", d(2026, 10, 1));
        e.telefones = vec!["75988053333".into()];
        let o = FetchOptions { min_dias_atraso: Some(15), exclude_situacoes: vec![1], ..opts() };
        let (items, st) = build_view(&carteira(vec![pago, b, c, e]), &o, &nenhum, None);
        assert_eq!(motivo(&items, 1).as_deref(), Some("pago_recente"));
        assert_eq!(motivo(&items, 2).as_deref(), Some("situacao_excluida"));
        assert_eq!(motivo(&items, 3).as_deref(), Some("fora_da_faixa"));
        assert_eq!(motivo(&items, 4).as_deref(), Some("situacao_excluida"));
        assert_eq!((st.excluidos_pago_recente, st.excluidos_situacao, st.excluidos_fora_da_faixa), (1, 2, 1));
    }

    #[test]
    fn konfiansa_fast_melhor_celular_pula_o_primeiro_em_optout() {
        let mut p = proc_(1, 48, "EM COBRANÇA", d(2026, 10, 1));
        p.telefones = vec!["7532221111".into(), FONE1.into(), FONE2.into()]; // fixo, opt-out, livre
        let optout = |t: &str| crate::db::Database::opt_out_key(t) == crate::db::Database::opt_out_key(FONE1);
        let (items, _) = build_view(&carteira(vec![p.clone()]), &opts(), &optout, None);
        assert_eq!(items[0].telefone.as_deref(), Some("5575988050000"));
        assert_eq!(items[0].telefones_optout, 1);
        assert_eq!(items[0].todos_telefones, vec!["5575988052539".to_string(), "5575988050000".to_string()]);
        // Todos em opt-out: sai do lote, sem telefone.
        let todos = |_: &str| true;
        let (items, st) = build_view(&carteira(vec![p.clone()]), &opts(), &todos, None);
        assert_eq!(items[0].motivo_exclusao.as_deref(), Some("optout"));
        assert_eq!(st.excluidos_optout, 1);
        // Só fixo: sem telefone.
        p.telefones = vec!["7532221111".into()];
        let (items, st) = build_view(&carteira(vec![p]), &opts(), &nenhum, None);
        assert_eq!(items[0].motivo_exclusao.as_deref(), Some("sem_telefone"));
        assert_eq!(st.excluidos_sem_telefone, 1);
    }

    fn vps_limpa() -> HashMap<String, VpsSuppressionResult> {
        HashMap::from([(CNPJ.to_string(), VpsSuppressionResult::default())])
    }

    #[test]
    fn konfiansa_fast_supressao_da_vps_e_optout_por_telefone() {
        let p = proc_(1, 48, "EM COBRANÇA", d(2026, 10, 1));
        // VPS limpa: entra.
        let (items, st) = build_view(&carteira(vec![p.clone()]), &opts(), &nenhum, Some(Ok(&vps_limpa())));
        assert!(items[0].motivo_exclusao.is_none() && st.vps_consultada);
        // Conversa ativa num telefone: CNPJ fora.
        let mut v = vps_limpa();
        v.get_mut(CNPJ).unwrap().telefones.insert("5575988050000".into(), VpsPhoneFlags { conversa_ativa: true, ..Default::default() });
        let (items, st) = build_view(&carteira(vec![p.clone()]), &opts(), &nenhum, Some(Ok(&v)));
        assert_eq!(items[0].motivo_exclusao.as_deref(), Some("vps_conversa"));
        assert_eq!(st.excluidos_vps, 1);
        // Opt-out na VPS só do 1º: pega o 2º.
        let mut v = vps_limpa();
        v.get_mut(CNPJ).unwrap().telefones.insert("557588052539".into(), VpsPhoneFlags { optout: true, ..Default::default() });
        let (items, _) = build_view(&carteira(vec![p.clone()]), &opts(), &nenhum, Some(Ok(&v)));
        assert_eq!(items[0].telefone.as_deref(), Some("5575988050000"));
        assert_eq!(items[0].telefones_optout, 1);
        // VPS fora do ar ou sem resposta para o documento: ninguém entra.
        let (items, st) = build_view(&carteira(vec![p.clone()]), &opts(), &nenhum, Some(Err("VPS sem resposta")));
        assert_eq!(items[0].motivo_exclusao.as_deref(), Some("vps_indisponivel"));
        assert_eq!(st.vps_erro.as_deref(), Some("VPS sem resposta"));
        let (items, _) = build_view(&carteira(vec![p]), &opts(), &nenhum, Some(Ok(&HashMap::new())));
        assert_eq!(items[0].motivo_exclusao.as_deref(), Some("vps_indisponivel"));
    }

    #[test]
    fn konfiansa_fast_pedido_da_vps_so_de_quem_passou() {
        let mut acordo = proc_(1, 3, "Acordo", d(2026, 10, 1));
        acordo.cnpj = "11111111000111".into();
        let ok = proc_(2, 48, "EM COBRANÇA", d(2026, 10, 1));
        let optout = |t: &str| crate::db::Database::opt_out_key(t) == crate::db::Database::opt_out_key(FONE1);
        let req = vps_request_items(&carteira(vec![acordo, ok]), &opts(), &optout);
        assert_eq!(req, vec![(CNPJ.to_string(), vec!["5575988050000".to_string()])]);
    }

    #[test]
    fn konfiansa_fast_um_contato_por_telefone_fica_o_mais_atrasado() {
        let novo = proc_(1, 48, "EM COBRANÇA", d(2026, 11, 1));
        let velho = proc_(2, 48, "EM COBRANÇA", d(2026, 9, 1));
        let (items, st) = build_view(&carteira(vec![novo, velho]), &opts(), &nenhum, None);
        assert_eq!(motivo(&items, 1).as_deref(), Some("telefone_repetido"));
        assert_eq!(motivo(&items, 2), None);
        assert_eq!((st.elegiveis, st.excluidos_telefone_repetido), (1, 1));
    }

    #[test]
    fn konfiansa_fast_extra_fields_compativeis_com_o_identificador_de_corpo() {
        let mut p = proc_(2600067340, 48, "EM COBRANÇA", d(2026, 9, 1));
        p.titulos.push(RawTitle { especie: "NF".into(), titulo: "123".into(), vencimento: d(2026, 8, 15) });
        let (items, _) = build_view(&carteira(vec![p]), &opts(), &nenhum, None);
        let it = &items[0];
        assert_eq!(it.titulos_texto, "NF - 123 - 15/08/2026\nDM - 2600067340-1 - 01/09/2026");
        assert_eq!((it.dias_atraso_max, it.qtd_titulos_abertos, it.vencimento_mais_antigo.as_str()), (102, 2, "15/08/2026"));
        let c = it.contato.as_ref().unwrap();
        assert_eq!((c.phone.as_str(), c.document.as_str(), c.name.as_str()), ("5575988052539", CNPJ, "EMPRESA FICTICIA LTDA"));
        let keys: Vec<&str> = c.extra_fields.keys().map(String::as_str).collect();
        assert_eq!(keys, vec!["CNPJ", "DIAS_ATRASO", "EMPRESA", "PROCESSO", "SITUACAO", "TITULOS", "VENCIMENTO"]);
        // Todos os marcadores do modelo 30d e os extras resolvem; nenhum sobra (fail-closed).
        let campos: HashMap<String, String> = c.extra_fields.clone().into_iter().collect();
        let cols: Vec<String> = campos.keys().cloned().collect();
        let modelo = format!("{}\nVencido desde [VENCIMENTO] ({{DIAS ATRASO}} dias) · {{{{SITUACAO}}}}", crate::live_cadence::DEFAULT_TEMPLATE_30D);
        let vars = crate::body_vars::classify_template_vars(&modelo, false, &cols, false);
        assert!(vars.iter().all(|v| matches!(v.origin, crate::body_vars::VarOrigin::SheetColumn(_))), "{:?}", vars);
        let final_ = crate::body_vars::render_contact_vars(&modelo, &c.name, &campos);
        assert!(crate::body_vars::find_unresolved_markers(&final_).is_empty(), "{}", final_);
        assert!(final_.contains("Prezado(a) EMPRESA FICTICIA LTDA - 00.000.000/0001-00"));
        assert!(final_.contains("Processo: 2600067340"));
        assert!(final_.contains("NF - 123 - 15/08/2026\nDM - 2600067340-1 - 01/09/2026"));
        assert!(final_.contains("Vencido desde 15/08/2026 (102 dias) · EM COBRANÇA"));
    }

    #[test]
    fn konfiansa_fast_cache_de_60s_e_atualizar_agora() {
        let cache = Mutex::new(TtlCache::<PortfolioKey, Arc<RawPortfolio>>::new(CACHE_TTL));
        let lock = Mutex::new(());
        let t0 = Instant::now();
        let agora = std::cell::Cell::new(t0);
        let chamadas = std::cell::Cell::new(0);
        let buscar = || { chamadas.set(chamadas.get() + 1); Ok(carteira(vec![])) };
        let k = (COBRADOR_MARCELA, None);
        let (_, cached, _) = cached_or_fetch(&cache, &lock, k, false, || agora.get(), buscar).unwrap();
        assert!(!cached);
        agora.set(t0 + Duration::from_secs(30));
        let (_, cached, idade) = cached_or_fetch(&cache, &lock, k, false, || agora.get(), buscar).unwrap();
        assert!(cached && idade == Duration::from_secs(30));
        assert_eq!(chamadas.get(), 1);
        // "Atualizar agora": ignora o cache.
        let (_, cached, _) = cached_or_fetch(&cache, &lock, k, true, || agora.get(), buscar).unwrap();
        assert!(!cached);
        assert_eq!(chamadas.get(), 2);
        // Venceu os 60 s: consulta de novo.
        agora.set(t0 + Duration::from_secs(95));
        let (_, cached, _) = cached_or_fetch(&cache, &lock, k, false, || agora.get(), buscar).unwrap();
        assert!(!cached);
        assert_eq!(chamadas.get(), 3);
        // Outro cobrador tem cache próprio; erro não entra no cache.
        let r = cached_or_fetch(&cache, &lock, (999, None), false, || agora.get(), || Err("Konfiansa fora".into()));
        assert!(r.is_err());
        let (_, cached, _) = cached_or_fetch(&cache, &lock, (999, None), false, || agora.get(), buscar).unwrap();
        assert!(!cached);
    }

    #[test]
    fn konfiansa_fast_sql_somente_leitura_em_lote() {
        let sql = portfolio_sql(151, None);
        let up = sql.to_uppercase();
        for proibida in ["INSERT ", "UPDATE ", "DELETE ", "MERGE ", "DROP ", "ALTER ", "EXEC", " INTO ", "TRUNCATE"] {
            assert!(!up.contains(proibida), "{}", proibida);
        }
        assert!(sql.contains("p.CodCobrador=151 AND p.CodProcessoSituacao NOT IN (2,5,11,14,17,18,22,26,27,28,35,40,45,50,51,52,53,54,60)"));
        assert!(sql.contains("OPTION (HASH JOIN)") && sql.contains("STRING_AGG"));
        assert!(!sql.contains("p.CodCliente="));
        assert!(portfolio_sql(151, Some(598)).contains("p.CodCobrador=151 AND p.CodCliente=598"));
        assert_eq!(sql.matches("SELECT").count(), 8, "uma consulta só, sem N+1");
        assert_eq!(sql.matches(';').count(), 1, "um comando só (o ';' é o separador dos telefones)");
    }

    #[test]
    fn konfiansa_fast_parse_das_linhas() {
        let linha = |proc_: i64, tit: &str, venc: &str| json!({
            "Processo": proc_, "Devedor": 7, "Credor": 598, "Situacao": 48, "SituacaoNome": "EM COBRANÇA",
            "Empresa": "EMPRESA FICTICIA LTDA", "Cnpj": "00.000.000/0001-00", "Especie": "DM", "Titulo": tit,
            "Vencimento": venc, "Hoje": "2026-11-25", "PagoRecente": 0, "AcordoAtivo": 1,
            "Fones": "75988052539;(75) 98805-0000;75988052539;"
        });
        let (h, ps) = parse_rows(&[linha(10, "A", "2026-09-01"), linha(10, "B", "2026-10-01"), linha(11, "C", "2026-10-05")]).unwrap();
        assert_eq!(h, hoje());
        assert_eq!(ps.len(), 2);
        assert_eq!(ps[0].titulos.len(), 2);
        assert_eq!(ps[0].cnpj, CNPJ);
        assert!(ps[0].acordo_ativo && !ps[0].pago_recente);
        assert_eq!(ps[0].telefones, vec!["75988052539".to_string(), "75988050000".to_string()]);
        // Linha ilegível: falha fechada.
        let mut ruim = linha(12, "D", "2026-10-05");
        ruim["Vencimento"] = json!("xx");
        assert!(parse_rows(&[ruim]).is_err());
        let mut ruim = linha(13, "E", "2026-10-05");
        ruim["AcordoAtivo"] = json!(null);
        assert!(parse_rows(&[ruim]).is_err());
        assert!(parse_rows(&[]).unwrap().1.is_empty());
    }

    #[test]
    fn konfiansa_fast_resumo_de_situacoes() {
        let ps = vec![proc_(1, 3, "Acordo", d(2026, 10, 1)), proc_(2, 48, "EM COBRANÇA", d(2026, 10, 1)), proc_(3, 48, "EM COBRANÇA", d(2026, 10, 1))];
        let r = situacoes_resumo(&carteira(ps));
        assert_eq!(r.len(), 2);
        assert!(r[0].bloqueada && r[0].codigo == 3 && r[0].quantidade == 1);
        assert!(!r[1].bloqueada && r[1].quantidade == 2);
    }
}

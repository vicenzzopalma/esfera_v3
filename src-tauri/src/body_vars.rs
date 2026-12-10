// ============================================================
// Esfera v3 — Identificador e trava universal de corpo (body_vars.rs)
// Módulo puro (sem I/O): acha marcadores de variável no texto da campanha
// ([X], {X}, {{X}}, <X>), diz de onde vem o valor de cada um e confere, no
// texto final de cada contato, que nenhum marcador sobrou.
// Parênteses comuns do português — "Prezado(a)", "(SPC/Serasa)" — nunca são variável.
// ============================================================

use std::collections::HashMap;

/// De onde vem o valor de um marcador.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VarOrigin {
    /// Nome do contato ({nome}, [NOME], {NOME DEVEDOR}...).
    ContactName,
    /// Coluna da planilha importada (nome original da coluna).
    SheetColumn(String),
    /// Dado do Konfiansa (só com o vínculo Konfiansa ligado; Fase 3).
    Konfiansa(String),
    /// Sem origem: sairia cru para o cliente.
    Unknown,
}

/// Marcador encontrado no texto, com a chave normalizada e a origem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateVar {
    pub raw: String,
    pub key: String,
    pub origin: VarOrigin,
}

/// Apelidos do nome do contato (chave normalizada sem espaços), os mesmos da IA mais "primeiro nome".
const NAME_ALIASES: &[&str] = &[
    "nome", "name", "nomedevedor", "nomedodevedor", "devedor", "razaosocial", "razao", "nomefantasia",
    "cliente", "nomecliente", "nomedocliente", "contato", "nomecontato", "nomedocontato", "nomecompleto",
    "destinatario", "primeironome",
];

/// Variáveis que só o Konfiansa preenche.
pub const KONFIANSA_KEYS: &[&str] = &["empresa", "cnpj", "processo", "titulos", "vencimento"];

/// Chave de comparação: sem acentos, minúscula, separadores (espaço, `_`, `-`) viram um espaço.
pub fn normalize_var_key(name: &str) -> String {
    let mapped: String = name
        .trim()
        .to_lowercase()
        .chars()
        .map(|c| match c {
            'á' | 'à' | 'â' | 'ã' | 'ä' => 'a',
            'é' | 'è' | 'ê' | 'ë' => 'e',
            'í' | 'ì' | 'î' | 'ï' => 'i',
            'ó' | 'ò' | 'ô' | 'õ' | 'ö' => 'o',
            'ú' | 'ù' | 'û' | 'ü' => 'u',
            'ç' => 'c',
            '_' | '-' => ' ',
            c if c.is_whitespace() => ' ',
            c => c,
        })
        .collect();
    mapped.split(' ').filter(|p| !p.is_empty()).collect::<Vec<_>>().join(" ")
}

fn is_name_alias(key: &str) -> bool {
    let compact: String = key.chars().filter(|c| *c != ' ').collect();
    NAME_ALIASES.contains(&compact.as_str())
}

/// Um marcador achado no texto: posição (bytes), texto completo e o de dentro.
struct Marker {
    start: usize,
    end: usize,
    inner: String,
}

const DELIMS: [char; 6] = ['[', ']', '{', '}', '<', '>'];

fn valid_inner(inner: &str, angle: bool) -> bool {
    let t = inner.trim();
    if t.chars().count() < 2 || t.chars().count() > 60 { return false; }
    if inner.contains('\n') || inner.contains('\r') { return false; }
    if !t.chars().any(|c| c.is_alphabetic()) { return false; }
    if inner.chars().any(|c| DELIMS.contains(&c)) { return false; }
    if angle {
        // <...> colado e só com letras/números/espaço/_/-: não pega "a < 5 e b > 3" nem operadores soltos.
        return t.len() == inner.len() && t.chars().all(|c| c.is_alphanumeric() || c == ' ' || c == '_' || c == '-');
    }
    true
}

/// Todos os marcadores do texto. `skip_spin`: blocos {a|b} são spintax, não variável.
fn scan_markers(text: &str, skip_spin: bool) -> Vec<Marker> {
    let mut out: Vec<Marker> = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        // {{X}}
        if c == b'{' && bytes.get(i + 1) == Some(&b'{') {
            if let Some(rel) = text[i + 2..].find("}}") {
                let inner = &text[i + 2..i + 2 + rel];
                if valid_inner(inner, false) && !inner.contains('|') {
                    let end = i + 2 + rel + 2;
                    out.push(Marker { start: i, end, inner: inner.to_string() });
                    i = end;
                    continue;
                }
            }
        }
        let close = match c { b'[' => Some(b']'), b'{' => Some(b'}'), b'<' => Some(b'>'), _ => None };
        if let Some(close) = close {
            // Fecha no primeiro delimitador que aparecer: marcador sem nada aninhado.
            let after = &text[i + 1..];
            if let Some(rel) = after.find(|ch: char| DELIMS.contains(&ch)) {
                if after.as_bytes()[rel] == close {
                    let inner = &after[..rel];
                    let spin = c == b'{' && inner.contains('|');
                    if valid_inner(inner, c == b'<') && !(spin && skip_spin) {
                        let end = i + 1 + rel + 1;
                        out.push(Marker { start: i, end, inner: inner.to_string() });
                        i = end;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }
    out
}

/// Marcadores de variável do texto, sem repetição, na ordem em que aparecem.
pub fn extract_template_vars(text: &str, use_spintax: bool) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for m in scan_markers(text, use_spintax) {
        let raw = text[m.start..m.end].to_string();
        if !out.contains(&raw) { out.push(raw); }
    }
    out
}

fn origin_for(key: &str, sheet_columns: &[String], konfiansa_enabled: bool) -> VarOrigin {
    // A planilha tem prioridade: ela traz o valor de cada contato.
    if let Some(col) = sheet_columns.iter().find(|c| normalize_var_key(c) == key) {
        return VarOrigin::SheetColumn(col.clone());
    }
    if is_name_alias(key) {
        return VarOrigin::ContactName;
    }
    if konfiansa_enabled && KONFIANSA_KEYS.contains(&key) {
        return VarOrigin::Konfiansa(key.to_string());
    }
    VarOrigin::Unknown
}

/// Marcadores com a origem de cada um. `konfiansa_enabled` só na Régua/vínculo (Fase 3).
pub fn classify_template_vars(text: &str, use_spintax: bool, sheet_columns: &[String], konfiansa_enabled: bool) -> Vec<TemplateVar> {
    let mut out: Vec<TemplateVar> = Vec::new();
    for m in scan_markers(text, use_spintax) {
        let raw = text[m.start..m.end].to_string();
        if out.iter().any(|v| v.raw == raw) { continue; }
        let key = normalize_var_key(&m.inner);
        let origin = origin_for(&key, sheet_columns, konfiansa_enabled);
        out.push(TemplateVar { raw, key, origin });
    }
    out
}

/// Item 223 (10/12): nome da planilha com CNPJ/CPF ou outro número na frente ("52.906.128 Thiago dos
/// Reis") perde o prefixo antes da IA e da trava de valores: "52.906.128" parecia quantia com milhar e
/// barrava o contato. Prefixo = só dígitos e . - / espaço, com 5 ou mais dígitos, seguido de letra.
/// Sem letra depois (nome que é só número), fica como está.
pub fn strip_document_prefix(name: &str) -> String {
    let t = name.trim();
    let mut digits = 0;
    let mut end = 0;
    for (i, c) in t.char_indices() {
        if c.is_ascii_digit() { digits += 1; }
        else if !matches!(c, '.' | '-' | '/' | ' ' | '\u{2013}' | ':' | '|' | ',') { break; }
        end = i + c.len_utf8();
    }
    if digits < 5 { return t.to_string(); }
    let rest = t[end..].trim_start_matches(|c: char| !c.is_alphanumeric()).trim();
    if rest.chars().next().is_some_and(|c| c.is_alphabetic()) { rest.to_string() } else { t.to_string() }
}

/// Preenche os marcadores do contato: colunas da planilha (prioridade) e o nome. Valor vazio
/// ou só espaços não substitui: o marcador fica para a trava final bloquear o contato.
/// Blocos spintax {a|b} nunca são tocados.
pub fn render_contact_vars(text: &str, contact_name: &str, extra_fields: &HashMap<String, String>) -> String {
    let fields: HashMap<String, &str> = extra_fields
        .iter()
        .filter(|(_, v)| !v.trim().is_empty())
        .map(|(k, v)| (normalize_var_key(k), v.trim()))
        .collect();
    let name = contact_name.trim();
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for m in scan_markers(text, true) {
        let key = normalize_var_key(&m.inner);
        let value = fields.get(&key).copied().or_else(|| (is_name_alias(&key) && !name.is_empty()).then_some(name));
        if let Some(v) = value {
            out.push_str(&text[last..m.start]);
            out.push_str(v);
            last = m.end;
        }
    }
    out.push_str(&text[last..]);
    out
}

/// Marcadores que sobraram no texto final ([X], {X}, {{X}}, <X> e também {a|b} não resolvido).
pub fn find_unresolved_markers(text: &str) -> Vec<String> {
    extract_template_vars(text, false)
}

const SHIELD_OPEN: char = '\u{2}';
const SHIELD_CLOSE: char = '\u{3}';

/// Resolve o spintax sem engolir variável entre chaves: o motor trataria {PROCESSO} como bloco
/// de uma opção e mandaria "PROCESSO" sem as chaves, escondendo o marcador da trava final.
pub fn resolve_spintax_keeping_markers(text: &str) -> String {
    let mut shielded = String::with_capacity(text.len());
    let mut last = 0;
    for m in scan_markers(text, true) {
        if !text[m.start..m.end].starts_with('{') { continue; }
        shielded.push_str(&text[last..m.start]);
        shielded.push_str(&text[m.start..m.end].replace('{', &SHIELD_OPEN.to_string()).replace('}', &SHIELD_CLOSE.to_string()));
        last = m.end;
    }
    shielded.push_str(&text[last..]);
    crate::spintax::resolve_spintax(&shielded).replace(SHIELD_OPEN, "{").replace(SHIELD_CLOSE, "}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Item 223 (10/12): CNPJ/número na frente do nome sai antes da IA e da trava de valores.
    #[test]
    fn nome_perde_prefixo_de_cnpj_ou_numero() {
        assert_eq!(strip_document_prefix("52.906.128 Thiago dos Reis Coutinho"), "Thiago dos Reis Coutinho");
        assert_eq!(strip_document_prefix("12.345.678/0001-90 - Transportes Ltda"), "Transportes Ltda");
        assert_eq!(strip_document_prefix(" 123.456.789-00 Maria "), "Maria");
        // Sem prefixo, número curto no nome ou nome que é só número: fica como está.
        assert_eq!(strip_document_prefix("Cgs Transportes LTDA - 2 Jr Empreendimentos"), "Cgs Transportes LTDA - 2 Jr Empreendimentos");
        assert_eq!(strip_document_prefix("3M do Brasil"), "3M do Brasil");
        assert_eq!(strip_document_prefix("52.906.128"), "52.906.128");
        assert_eq!(strip_document_prefix(""), "");
        // A mensagem dos contatos 8072/8073/8074 (campanha 29) era barrada pela trava de valores.
        let msg = "Olá {nome}, tudo bem?";
        let antes = render_contact_vars(msg, "52.906.128 Thiago dos Reis Coutinho", &HashMap::new());
        assert!(crate::ai_engine::AiEngine::has_money(&antes), "{}", antes);
        let depois = render_contact_vars(msg, &strip_document_prefix("52.906.128 Thiago dos Reis Coutinho"), &HashMap::new());
        assert!(!crate::ai_engine::AiEngine::has_money(&depois), "{}", depois);
    }

    fn cols(v: &[&str]) -> Vec<String> { v.iter().map(|s| s.to_string()).collect() }

    #[test]
    fn body_vars_extrai_todos_os_delimitadores() {
        let t = "Olá [EMPRESA], visita em [DATA CONVIDADA]. Processo {PROCESSO}, CNPJ {{CNPJ}}, título <TITULO>.";
        assert_eq!(extract_template_vars(t, true), vec!["[EMPRESA]", "[DATA CONVIDADA]", "{PROCESSO}", "{{CNPJ}}", "<TITULO>"]);
    }

    #[test]
    fn body_vars_ignora_parenteses_e_spintax() {
        let t = "Prezado(a) cliente, evite restrição (SPC/Serasa) no (11). {Oi|Olá}, tudo bem?";
        assert!(extract_template_vars(t, true).is_empty());
        // Com o spintax desligado o bloco {Oi|Olá} sairia com as chaves: é marcador.
        assert_eq!(extract_template_vars(t, false), vec!["{Oi|Olá}"]);
    }

    #[test]
    fn body_vars_ignora_comparacoes_e_colchetes_sem_letra() {
        assert!(extract_template_vars("Se a < 5 e b > 3, item [1] e [ ] vazio, nota <3", true).is_empty());
        assert!(extract_template_vars("Lista [\nquebrada]", true).is_empty());
    }

    #[test]
    fn body_vars_normaliza_chave() {
        assert_eq!(normalize_var_key("  Razão   Social "), "razao social");
        assert_eq!(normalize_var_key("DATA_CONVIDADA"), "data convidada");
        assert_eq!(normalize_var_key("Data-Convidada"), "data convidada");
        assert_eq!(normalize_var_key("Títulos"), "titulos");
    }

    #[test]
    fn body_vars_classifica_origem() {
        let t = "{nome}, [RAZAO SOCIAL] em [DATA CONVIDADA]: [PROCESSO] {TITULOS} [SEM COLUNA]";
        let vars = classify_template_vars(t, true, &cols(&["Razão Social", "Data Convidada"]), false);
        let origin = |raw: &str| vars.iter().find(|v| v.raw == raw).unwrap().origin.clone();
        assert_eq!(origin("{nome}"), VarOrigin::ContactName);
        assert_eq!(origin("[RAZAO SOCIAL]"), VarOrigin::SheetColumn("Razão Social".into()));
        assert_eq!(origin("[DATA CONVIDADA]"), VarOrigin::SheetColumn("Data Convidada".into()));
        assert_eq!(origin("[PROCESSO]"), VarOrigin::Unknown);
        assert_eq!(origin("{TITULOS}"), VarOrigin::Unknown);
        assert_eq!(origin("[SEM COLUNA]"), VarOrigin::Unknown);
    }

    #[test]
    fn body_vars_konfiansa_so_com_vinculo_e_planilha_tem_prioridade() {
        let t = "[PROCESSO] [CNPJ]";
        let on = classify_template_vars(t, true, &cols(&["cnpj"]), true);
        assert_eq!(on[0].origin, VarOrigin::Konfiansa("processo".into()));
        assert_eq!(on[1].origin, VarOrigin::SheetColumn("cnpj".into()));
        let off = classify_template_vars(t, true, &[], false);
        assert!(off.iter().all(|v| v.origin == VarOrigin::Unknown));
        // Sem coluna, os apelidos do nome continuam sendo o nome do contato.
        assert_eq!(classify_template_vars("[NOME DEVEDOR] [Primeiro Nome]", true, &[], false).iter().map(|v| v.origin.clone()).collect::<Vec<_>>(),
            vec![VarOrigin::ContactName, VarOrigin::ContactName]);
    }

    #[test]
    fn body_vars_render_preenche_por_contato() {
        let mut f = HashMap::new();
        f.insert("Data Convidada".to_string(), "10/12".to_string());
        f.insert("Vazia".to_string(), "   ".to_string());
        let t = "{Oi|Olá} [NOME], visita em [data_convidada] e {Data Convidada}. [VAZIA] [AUSENTE]";
        let r = render_contact_vars(t, "Cliente Teste", &f);
        assert_eq!(r, "{Oi|Olá} Cliente Teste, visita em 10/12 e 10/12. [VAZIA] [AUSENTE]");
        assert_eq!(find_unresolved_markers(&crate::spintax::resolve_spintax(&r)), vec!["[VAZIA]", "[AUSENTE]"]);
    }

    #[test]
    fn body_vars_render_sem_nome_deixa_o_marcador() {
        let r = render_contact_vars("Olá [NOME]", "  ", &HashMap::new());
        assert_eq!(find_unresolved_markers(&r), vec!["[NOME]"]);
    }

    #[test]
    fn body_vars_spintax_nao_engole_variavel() {
        for _ in 0..20 {
            let r = resolve_spintax_keeping_markers("{Oi|Olá} {DATA CONVIDADA}, {{CNPJ}} {Bom dia {nome}|Boa tarde}");
            assert!(r.starts_with("Oi {DATA CONVIDADA}, {{CNPJ}} ") || r.starts_with("Olá {DATA CONVIDADA}, {{CNPJ}} "), "{}", r);
            assert!(r.ends_with("Bom dia {nome}") || r.ends_with("Boa tarde"), "{}", r);
        }
    }

    #[test]
    fn body_vars_residuo_final() {
        assert_eq!(find_unresolved_markers("Olá {nome}, [EMPRESA] <DATA> {{CNPJ}} {a|b}"), vec!["{nome}", "[EMPRESA]", "<DATA>", "{{CNPJ}}", "{a|b}"]);
        assert!(find_unresolved_markers("Prezado(a) cliente, (SPC/Serasa) em 48h. Responda SAIR.").is_empty());
    }
}

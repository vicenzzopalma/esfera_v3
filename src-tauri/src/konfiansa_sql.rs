// ============================================================
// Esfera v3: acesso ao Konfiansa, SOMENTE LEITURA (konfiansa_sql.rs)
//
// Ordem do dono, 17/12/2026: no Konfiansa só se olha, nunca se mexe. Caminho único: SELECT no banco
// KonfiansaRealess com o usuário Konfiansa_BI. Não existe outro caminho nem usuário de reserva.
//
// ODBC do próprio Windows (odbc32 + driver "SQL Server", presente em toda instalação): nenhuma
// dependência nova no Cargo. A senha vem do cofre do Windows (CredRead) a cada consulta e só existe
// na memória deste processo: nunca em arquivo, log, linha de comando ou variável de ambiente.
//
// Regras de uso: uma consulta por vez, limite de 60 s, conexão fechada no fim. Login recusado ou
// 3 falhas seguidas desligam o acesso até o Esfera ser reaberto.
// ============================================================

use std::ffi::c_void;
use std::sync::Mutex;

use serde_json::{Map, Value};

const SERVIDOR: &str = "tcp:192.168.1.209";
const BANCO: &str = "KonfiansaRealess";
const USUARIO: &str = "Konfiansa_BI";
/// Credencial genérica do Gerenciador de Credenciais do Windows.
const CREDENCIAL: &str = "konfiansa-bi-sql";
const LOGIN_TIMEOUT_S: usize = 8;
const CONSULTA_TIMEOUT_S: usize = 60;
const MAX_FALHAS: u32 = 3;

/// Mostrado na tela quando este computador não tem a credencial.
pub const NAO_CONFIGURADO: &str = "Acesso ao Konfiansa não configurado neste computador.";

// ------------------------------------------------------------------
// Regras (puras, testadas)
// ------------------------------------------------------------------

const PROIBIDAS: [&str; 27] = [
    "INSERT", "UPDATE", "DELETE", "MERGE", "INTO", "EXEC", "EXECUTE", "DROP", "ALTER", "CREATE", "TRUNCATE", "GRANT", "REVOKE", "DENY",
    "BACKUP", "RESTORE", "DBCC", "KILL", "SHUTDOWN", "WAITFOR", "OPENROWSET", "OPENQUERY", "OPENDATASOURCE", "USE", "SET", "DECLARE", "GO",
];

/// Só passa um único SELECT (ou WITH ... SELECT): nada que grave, execute ou junte comandos.
pub fn validar_somente_leitura(sql: &str) -> Result<(), String> {
    let mut fora = String::with_capacity(sql.len());
    let mut no_texto = false;
    for c in sql.chars() {
        if c == '\'' { no_texto = !no_texto; fora.push(' '); } else if !no_texto { fora.push(c); }
    }
    let erro = |m: &str| Err(format!("Consulta ao Konfiansa recusada: {}.", m));
    if no_texto { return erro("texto sem fechar"); }
    if fora.contains(';') || fora.contains("--") || fora.contains("/*") { return erro("só uma consulta por vez, sem comentário"); }
    let palavras: Vec<String> = fora.split(|c: char| !(c.is_alphanumeric() || c == '_')).filter(|p| !p.is_empty()).map(str::to_uppercase).collect();
    if !matches!(palavras.first().map(String::as_str), Some("SELECT" | "WITH")) { return erro("somente SELECT"); }
    if let Some(p) = palavras.iter().find(|p| PROIBIDAS.contains(&p.as_str()) || p.starts_with("SP_") || p.starts_with("XP_")) {
        return erro(&format!("somente SELECT, sem {}", p));
    }
    Ok(())
}

/// Falha de uma consulta: `login` = o servidor recusou o usuário ou a senha.
#[derive(Debug, Clone, PartialEq)]
struct Falha {
    login: bool,
    msg: String,
}

/// Desliga o acesso sozinho: login recusado na 1ª vez, ou 3 falhas seguidas de qualquer tipo.
#[derive(Debug, Default)]
struct Disjuntor {
    falhas: u32,
    desligado: Option<String>,
}

impl Disjuntor {
    const fn novo() -> Self {
        Self { falhas: 0, desligado: None }
    }

    fn liberado(&self) -> Result<(), String> {
        self.desligado.clone().map_or(Ok(()), Err)
    }

    fn registrar(&mut self, falha: Option<&Falha>) {
        let Some(f) = falha else { self.falhas = 0; return };
        self.falhas += 1;
        if f.login {
            self.desligado = Some("Konfiansa recusou o login: acesso desligado até reabrir o Esfera. Avise o responsável antes de tentar de novo.".into());
        } else if self.falhas >= MAX_FALHAS {
            self.desligado = Some(format!("Konfiansa falhou {} vezes seguidas: acesso desligado até reabrir o Esfera. Última falha: {}", self.falhas, f.msg));
        }
    }
}

/// Valor da coluna em JSON pelo tipo SQL: número, sim/não ou texto.
fn valor(tipo: i16, texto: Option<String>) -> Value {
    let Some(t) = texto else { return Value::Null };
    match tipo {
        -7 => Value::Bool(t.trim() == "1"),
        // NUMERIC, DECIMAL, INTEGER, SMALLINT, FLOAT, REAL, DOUBLE, TINYINT, BIGINT
        2..=8 | -6 | -5 => {
            let n = t.trim();
            n.parse::<i64>().map(Value::from).or_else(|_| n.parse::<f64>().map(Value::from)).unwrap_or(Value::String(t))
        }
        _ => Value::String(t),
    }
}

// ------------------------------------------------------------------
// Cofre do Windows
// ------------------------------------------------------------------

#[repr(C)]
struct CredentialW {
    flags: u32,
    tipo: u32,
    target: *mut u16,
    comment: *mut u16,
    last_written: [u32; 2],
    blob_size: u32,
    blob: *mut u8,
    persist: u32,
    attribute_count: u32,
    attributes: *mut c_void,
    target_alias: *mut u16,
    user_name: *mut u16,
}

#[link(name = "advapi32")]
extern "system" {
    fn CredReadW(target: *const u16, tipo: u32, flags: u32, out: *mut *mut CredentialW) -> i32;
    fn CredFree(p: *mut c_void);
}

fn largo(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Senha do Konfiansa_BI (UTF-16). Sem credencial, ou credencial de outro usuário: não configurado.
fn senha_do_cofre(nome: &str) -> Result<Vec<u16>, String> {
    let alvo = largo(nome);
    let mut p: *mut CredentialW = std::ptr::null_mut();
    // SAFETY: `alvo` termina em zero e fica vivo na chamada; `p` só é lido se CredReadW confirmar, e é liberado uma vez.
    unsafe {
        if CredReadW(alvo.as_ptr(), 1, 0, &mut p) == 0 || p.is_null() { return Err(NAO_CONFIGURADO.into()); }
        let c = &*p;
        let mut usuario = String::new();
        if !c.user_name.is_null() {
            let n = (0..256).take_while(|i| *c.user_name.add(*i) != 0).count();
            usuario = String::from_utf16_lossy(std::slice::from_raw_parts(c.user_name, n));
        }
        // Cópia byte a byte: o ponteiro do blob não garante alinhamento de u16.
        let senha: Vec<u16> = if c.blob.is_null() { vec![] } else {
            std::slice::from_raw_parts(c.blob, c.blob_size as usize).chunks_exact(2).map(|b| u16::from_le_bytes([b[0], b[1]])).collect()
        };
        CredFree(p as *mut c_void);
        if !usuario.trim().eq_ignore_ascii_case(USUARIO) || senha.is_empty() { return Err(NAO_CONFIGURADO.into()); }
        Ok(senha)
    }
}

// ------------------------------------------------------------------
// ODBC do Windows
// ------------------------------------------------------------------

type Handle = *mut c_void;

#[link(name = "odbc32")]
extern "system" {
    fn SQLAllocHandle(tipo: i16, pai: Handle, out: *mut Handle) -> i16;
    fn SQLFreeHandle(tipo: i16, h: Handle) -> i16;
    fn SQLSetEnvAttr(env: Handle, attr: i32, valor: *mut c_void, len: i32) -> i16;
    fn SQLSetConnectAttrW(dbc: Handle, attr: i32, valor: *mut c_void, len: i32) -> i16;
    fn SQLSetStmtAttrW(stmt: Handle, attr: i32, valor: *mut c_void, len: i32) -> i16;
    fn SQLDriverConnectW(dbc: Handle, janela: *mut c_void, entrada: *const u16, len: i16, saida: *mut u16, max: i16, n: *mut i16, modo: u16) -> i16;
    fn SQLDisconnect(dbc: Handle) -> i16;
    fn SQLExecDirectW(stmt: Handle, sql: *const u16, len: i32) -> i16;
    fn SQLNumResultCols(stmt: Handle, n: *mut i16) -> i16;
    fn SQLDescribeColW(stmt: Handle, col: u16, nome: *mut u16, max: i16, n: *mut i16, tipo: *mut i16, tam: *mut usize, dec: *mut i16, nulo: *mut i16) -> i16;
    fn SQLFetch(stmt: Handle) -> i16;
    fn SQLGetData(stmt: Handle, col: u16, tipo_c: i16, buf: *mut c_void, max: isize, ind: *mut isize) -> i16;
    fn SQLGetDiagRecW(tipo: i16, h: Handle, rec: i16, estado: *mut u16, nativo: *mut i32, msg: *mut u16, max: i16, n: *mut i16) -> i16;
}

const ENV: i16 = 1;
const DBC: i16 = 2;
const STMT: i16 = 3;
const SEM_DADOS: i16 = 100;
const SQL_C_WCHAR: i16 = -8;

fn ok(r: i16) -> bool {
    r == 0 || r == 1
}

/// Handle do ODBC liberado sozinho; a conexão (`DBC`) também é fechada.
struct Guarda {
    tipo: i16,
    h: Handle,
    conectado: bool,
}

impl Guarda {
    fn novo(tipo: i16, pai: Handle) -> Result<Self, Falha> {
        let mut h: Handle = std::ptr::null_mut();
        // SAFETY: `h` é um destino válido; `pai` é nulo (ENV) ou um handle vivo do nível acima.
        if !ok(unsafe { SQLAllocHandle(tipo, pai, &mut h) }) {
            return Err(Falha { login: false, msg: "ODBC do Windows indisponível.".into() });
        }
        Ok(Self { tipo, h, conectado: false })
    }

    /// Primeira mensagem do ODBC para este handle. O texto do driver não traz a senha.
    fn falha(&self) -> Falha {
        let (mut estado, mut msg) = ([0u16; 6], [0u16; 512]);
        let (mut nativo, mut n) = (0i32, 0i16);
        // SAFETY: os tamanhos passados são os dos vetores locais.
        let r = unsafe { SQLGetDiagRecW(self.tipo, self.h, 1, estado.as_mut_ptr(), &mut nativo, msg.as_mut_ptr(), 512, &mut n) };
        if !ok(r) { return Falha { login: false, msg: "falha sem detalhe do ODBC".into() }; }
        let estado = String::from_utf16_lossy(&estado[..5]);
        let texto = String::from_utf16_lossy(&msg[..(n.max(0) as usize).min(511)]);
        let texto = texto.rsplit(']').next().unwrap_or("").trim().to_string();
        Falha { login: estado == "28000" || nativo == 18456, msg: format!("{} ({}/{})", texto, estado, nativo) }
    }
}

impl Drop for Guarda {
    fn drop(&mut self) {
        // SAFETY: o handle foi criado em `novo` e só é liberado aqui; os filhos caem antes (ordem de declaração).
        unsafe {
            if self.conectado { SQLDisconnect(self.h); }
            SQLFreeHandle(self.tipo, self.h);
        }
    }
}

fn ler_coluna(stmt: &Guarda, col: u16) -> Result<Option<String>, Falha> {
    let mut buf = [0u16; 2048];
    let mut out: Vec<u16> = Vec::new();
    loop {
        let mut ind = 0isize;
        // SAFETY: o tamanho em bytes é o do vetor local.
        let r = unsafe { SQLGetData(stmt.h, col, SQL_C_WCHAR, buf.as_mut_ptr() as *mut c_void, std::mem::size_of_val(&buf) as isize, &mut ind) };
        if r == SEM_DADOS { break; }
        if !ok(r) { return Err(stmt.falha()); }
        if ind == -1 { return Ok(None); }
        // Texto maior que o vetor vem em pedaços, cada um terminado em zero.
        let cheio = buf.len() - 1;
        let n = if ind < 0 { cheio } else { (ind as usize / 2).min(cheio) };
        out.extend_from_slice(&buf[..n]);
        if r == 0 { break; }
    }
    Ok(Some(String::from_utf16_lossy(&out)))
}

fn consultar(sql: &str, senha: &mut Vec<u16>) -> Result<Vec<Value>, Falha> {
    let env = Guarda::novo(ENV, std::ptr::null_mut())?;
    // SAFETY: atributos inteiros vão no próprio ponteiro, como o ODBC pede.
    unsafe { SQLSetEnvAttr(env.h, 200, 3 as *mut c_void, 0) }; // ODBC 3
    let mut dbc = Guarda::novo(DBC, env.h)?;
    unsafe {
        SQLSetConnectAttrW(dbc.h, 103, LOGIN_TIMEOUT_S as *mut c_void, 0); // limite do login
        SQLSetConnectAttrW(dbc.h, 101, 1 as *mut c_void, 0); // somente leitura
    }
    let mut cs: Vec<u16> = format!("DRIVER={{SQL Server}};SERVER={};DATABASE={};UID={};APP=Esfera v3;PWD={{", SERVIDOR, BANCO, USUARIO).encode_utf16().collect();
    cs.reserve_exact(senha.len() * 2 + 2);
    for c in senha.iter() {
        cs.push(*c);
        if *c == b'}' as u16 { cs.push(*c); }
    }
    cs.extend([b'}' as u16, 0]);
    senha.fill(0);
    // SAFETY: `cs` termina em zero (-3 = SQL_NTS); modo 0 nunca abre janela pedindo senha.
    let r = unsafe { SQLDriverConnectW(dbc.h, std::ptr::null_mut(), cs.as_ptr(), -3, std::ptr::null_mut(), 0, std::ptr::null_mut(), 0) };
    cs.fill(0);
    std::hint::black_box(&cs);
    if !ok(r) { return Err(dbc.falha()); }
    dbc.conectado = true;

    let stmt = Guarda::novo(STMT, dbc.h)?;
    let texto = largo(sql);
    // SAFETY: `texto` termina em zero e vive até o fim da leitura; os destinos são variáveis locais.
    unsafe {
        if !ok(SQLSetStmtAttrW(stmt.h, 0, CONSULTA_TIMEOUT_S as *mut c_void, 0)) { return Err(stmt.falha()); } // limite da consulta
        if !ok(SQLExecDirectW(stmt.h, texto.as_ptr(), -3)) { return Err(stmt.falha()); }
    }
    let mut n = 0i16;
    if !ok(unsafe { SQLNumResultCols(stmt.h, &mut n) }) { return Err(stmt.falha()); }
    let mut colunas: Vec<(String, i16)> = Vec::new();
    for i in 1..=n as u16 {
        let mut nome = [0u16; 129];
        let (mut len, mut tipo, mut tam, mut dec, mut nulo) = (0i16, 0i16, 0usize, 0i16, 0i16);
        if !ok(unsafe { SQLDescribeColW(stmt.h, i, nome.as_mut_ptr(), 129, &mut len, &mut tipo, &mut tam, &mut dec, &mut nulo) }) { return Err(stmt.falha()); }
        colunas.push((String::from_utf16_lossy(&nome[..(len.max(0) as usize).min(128)]), tipo));
    }
    let mut linhas = Vec::new();
    loop {
        let r = unsafe { SQLFetch(stmt.h) };
        if r == SEM_DADOS { return Ok(linhas); }
        if !ok(r) { return Err(stmt.falha()); }
        let mut linha = Map::new();
        for (i, (nome, tipo)) in colunas.iter().enumerate() {
            linha.insert(nome.clone(), valor(*tipo, ler_coluna(&stmt, i as u16 + 1)?));
        }
        linhas.push(Value::Object(linha));
    }
}

/// Guarda o disjuntor e, presa durante a consulta, garante uma por vez.
static ACESSO: Mutex<Disjuntor> = Mutex::new(Disjuntor::novo());

/// Roda um SELECT no Konfiansa e devolve as linhas. Bloqueia: chamar fora do runtime assíncrono.
pub fn query(sql: &str) -> Result<Vec<Value>, String> {
    validar_somente_leitura(sql)?;
    let mut acesso = ACESSO.lock().unwrap_or_else(|e| e.into_inner());
    acesso.liberado()?;
    let mut senha = senha_do_cofre(CREDENCIAL)?;
    let r = consultar(sql, &mut senha);
    acesso.registrar(r.as_ref().err());
    r.map_err(|f| acesso.liberado().err().unwrap_or_else(|| format!("Konfiansa: {}", f.msg)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn konfiansa_sql_so_aceita_um_select() {
        for bom in [
            "SELECT 1 AS n",
            "  WITH P AS (SELECT 1 AS a) SELECT a FROM P OPTION (HASH JOIN)",
            "SELECT STRING_AGG(x,';') AS f, 'update; delete -- it''s' AS t FROM T",
        ] {
            assert_eq!(validar_somente_leitura(bom), Ok(()), "{}", bom);
        }
        for ruim in [
            "", "INSERT INTO T VALUES(1)", "UPDATE T SET a=1", "delete from T", "EXEC sp_who", "sp_sqlexec 'SELECT 1'",
            "SELECT 1; DELETE FROM T", "SELECT * INTO X FROM T", "WITH P AS (SELECT 1 a) DELETE FROM P", "SELECT 1 -- x", "SELECT 'aberto",
            "SELECT * FROM OPENROWSET('a','b','c')", "WITH P AS (SELECT 1 a) MERGE T USING P ON 1=1",
        ] {
            assert!(validar_somente_leitura(ruim).is_err(), "{}", ruim);
        }
    }

    #[test]
    fn konfiansa_sql_login_recusado_desliga_na_primeira() {
        let mut d = Disjuntor::novo();
        assert!(d.liberado().is_ok());
        d.registrar(Some(&Falha { login: true, msg: "x".into() }));
        assert!(d.liberado().unwrap_err().contains("recusou o login"));
        d.registrar(None);
        assert!(d.liberado().is_err(), "só reabrindo o Esfera");
    }

    #[test]
    fn konfiansa_sql_tres_falhas_seguidas_desligam() {
        let f = Falha { login: false, msg: "tempo esgotado".into() };
        let mut d = Disjuntor::novo();
        d.registrar(Some(&f));
        d.registrar(Some(&f));
        d.registrar(None);
        d.registrar(Some(&f));
        d.registrar(Some(&f));
        assert!(d.liberado().is_ok(), "o sucesso no meio zera a conta");
        d.registrar(Some(&f));
        assert!(d.liberado().unwrap_err().contains("3 vezes seguidas"));
    }

    #[test]
    fn konfiansa_sql_valores_pelo_tipo() {
        assert_eq!(valor(4, Some("151".into())), Value::from(151));
        assert_eq!(valor(2, Some("2600000001".into())), Value::from(2600000001i64));
        assert_eq!(valor(3, Some(".50".into())), Value::from(0.5));
        assert_eq!(valor(-7, Some("1".into())), Value::Bool(true));
        assert_eq!(valor(12, Some("048".into())), Value::from("048"), "código em texto não vira número");
        assert_eq!(valor(4, None), Value::Null);
    }

    #[test]
    fn konfiansa_sql_sem_credencial_diz_que_nao_esta_configurado() {
        assert_eq!(senha_do_cofre("esfera-teste-credencial-que-nao-existe").unwrap_err(), NAO_CONFIGURADO);
    }

    /// Consulta de verdade (só contagem). Rodar à mão, uma vez: `--ignored konfiansa_sql_real`.
    #[test]
    #[ignore]
    fn konfiansa_sql_real() {
        let r = query("SELECT COUNT(*) AS n, CAST(GETDATE() AS date) AS hoje, CAST(1 AS bit) AS sim, N'ação' AS t, CAST(NULL AS int) AS v FROM ProcessoSituacao").unwrap();
        println!("{:?}", r);
        assert!(r[0]["n"].as_i64().unwrap() > 10);
        assert_eq!((r[0]["sim"].as_bool(), r[0]["t"].as_str(), r[0]["v"].is_null()), (Some(true), Some("ação"), true));
    }
}

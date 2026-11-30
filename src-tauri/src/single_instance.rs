//! Instância única (Item 106, 30/11/2026): dois Esfera abertos no mesmo banco rodaram a Régua em
//! dobro e um apertou VOLTAR no aparelho em que o outro digitava.
//!
//! A trava é uma porta local: quem consegue abrir é a 1ª instância; a 2ª avisa a 1ª para trazer a
//! janela para frente e sai. Só `std`, então vale também entre cópias do exe em pastas diferentes.

use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const PORTA: u16 = 47791;
const PEDIDO: &str = "ESFERA-MOSTRAR\n";
const RESPOSTA: &str = "ESFERA-OK\n";

type Acao = Box<dyn Fn() + Send>;

#[derive(Default)]
struct Estado {
    acao: Option<Acao>,
    /// A 2ª abertura chegou antes de a janela existir.
    pendente: bool,
}

#[derive(Clone, Default)]
pub struct Instancia(Arc<Mutex<Estado>>);

impl Instancia {
    /// Define como trazer a janela para frente (chamar no `setup` do app).
    pub fn ao_reabrir(&self, acao: impl Fn() + Send + 'static) {
        let mut estado = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if std::mem::take(&mut estado.pendente) {
            acao();
        }
        estado.acao = Some(Box::new(acao));
    }

    fn mostrar(&self) {
        let mut estado = self.0.lock().unwrap_or_else(|e| e.into_inner());
        match &estado.acao {
            Some(acao) => acao(),
            None => estado.pendente = true,
        }
    }
}

/// `None`: já existe um Esfera aberto (avisado), este deve encerrar.
/// Porta ocupada por outro programa não impede o Esfera de abrir.
pub fn adquirir(porta: u16) -> Option<Instancia> {
    let endereco = SocketAddr::from(([127, 0, 0, 1], porta));
    let instancia = Instancia::default();
    match TcpListener::bind(endereco) {
        Ok(ouvinte) => {
            let servida = instancia.clone();
            std::thread::spawn(move || {
                for conexao in ouvinte.incoming().flatten() {
                    atender(conexao, &servida);
                }
            });
            Some(instancia)
        }
        Err(erro) => {
            if avisar(endereco) {
                None
            } else {
                eprintln!("[INSTANCIA] Porta {porta} indisponível ({erro}) sem outro Esfera respondendo; abrindo sem trava.");
                Some(instancia)
            }
        }
    }
}

fn atender(mut conexao: TcpStream, instancia: &Instancia) {
    let _ = conexao.set_read_timeout(Some(Duration::from_secs(2)));
    let mut linha = String::new();
    if BufReader::new(&conexao).read_line(&mut linha).is_ok() && linha == PEDIDO {
        let _ = conexao.write_all(RESPOSTA.as_bytes());
        instancia.mostrar();
    }
}

fn avisar(endereco: SocketAddr) -> bool {
    let prazo = Duration::from_secs(5);
    let Ok(mut conexao) = TcpStream::connect_timeout(&endereco, prazo) else { return false };
    let _ = conexao.set_read_timeout(Some(prazo));
    if conexao.write_all(PEDIDO.as_bytes()).is_err() {
        return false;
    }
    let mut linha = String::new();
    BufReader::new(&conexao).read_line(&mut linha).is_ok() && linha == RESPOSTA
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    fn porta_livre() -> u16 {
        TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
    }

    #[test]
    fn segunda_abertura_sai_e_traz_a_primeira_para_frente() {
        let porta = porta_livre();
        let primeira = adquirir(porta).expect("a 1ª abre");
        let (tx, rx) = mpsc::channel();
        primeira.ao_reabrir(move || tx.send(()).unwrap());
        assert!(adquirir(porta).is_none());
        rx.recv_timeout(Duration::from_secs(5)).expect("janela da 1ª chamada");
    }

    #[test]
    fn pedido_antes_da_janela_existir_nao_se_perde() {
        let porta = porta_livre();
        let primeira = adquirir(porta).expect("a 1ª abre");
        assert!(adquirir(porta).is_none());
        std::thread::sleep(Duration::from_millis(200));
        let (tx, rx) = mpsc::channel();
        primeira.ao_reabrir(move || tx.send(()).unwrap());
        rx.recv_timeout(Duration::from_secs(5)).expect("pedido pendente atendido");
    }

    #[test]
    fn porta_ocupada_por_outro_programa_nao_impede_de_abrir() {
        let outro = TcpListener::bind("127.0.0.1:0").unwrap();
        let porta = outro.local_addr().unwrap().port();
        std::thread::spawn(move || drop(outro.accept()));
        assert!(adquirir(porta).is_some());
    }
}

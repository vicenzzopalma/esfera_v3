use super::{AdbManager, UiNode};
use std::thread::sleep;
use std::time::{Duration, Instant};

const LINKED: &[&str] = &[
    "Aparelhos conectados",
    "Dispositivos conectados",
    "Dispositivos vinculados",
    "Linked devices",
];
const LINK: &[&str] = &[
    "Conectar aparelho",
    "Conectar um aparelho",
    "Conectar dispositivo",
    "Conectar um dispositivo",
    "Vincular um dispositivo",
    "Link a device",
];
const BY_PHONE: &[&str] = &[
    "Conectar com número de telefone",
    "Conectar com o número de telefone",
    "Conectar usando número de telefone",
    "Conectar usando o número de telefone",
    "Link with phone number",
    "Link with phone number instead",
];
const MENU: &[&str] = &["Mais opções", "More options"];
const QR: &[&str] = &["Escanear código QR", "Escaneie o código QR", "Scan QR code"];
const ENTER_CODE: &[&str] = &[
    "Insira o código",
    "Digite o código",
    "Enter code",
    "Enter the code",
];
const CONFIRM: &[&str] = &[
    "Confirmar",
    "Conectar",
    "Avançar",
    "Confirm",
    "Link",
    "Next",
];

fn normalize_code(raw: &str) -> Result<String, String> {
    let raw = raw.trim();
    let code = if raw.as_bytes().get(4) == Some(&b'-') && raw.len() == 9 {
        raw.replacen('-', "", 1)
    } else {
        raw.to_owned()
    };
    if code.len() != 8 || !code.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err("Informe o código de 8 letras ou números exibido no outro dispositivo.".into());
    }
    Ok(code.to_ascii_uppercase())
}

fn labels(node: &UiNode) -> [&str; 2] {
    [node.text.trim(), node.description.trim()]
}

fn labeled<'a>(nodes: &'a [UiNode], options: &[&str]) -> Option<&'a UiNode> {
    nodes.iter().find(|node| {
        AdbManager::whatsapp_node(node)
            && labels(node).iter().any(|label| {
                options
                    .iter()
                    .any(|option| label.to_lowercase() == option.to_lowercase())
            })
    })
}

fn has_prefix(node: &UiNode, options: &[&str]) -> bool {
    AdbManager::whatsapp_node(node)
        && labels(node).iter().any(|label| {
            let label = label.to_lowercase();
            options
                .iter()
                .any(|prefix| label.starts_with(&prefix.to_lowercase()))
        })
}

fn code_prompt(nodes: &[UiNode]) -> bool {
    nodes.iter().any(|node| has_prefix(node, ENTER_CODE))
}

fn linked_count(nodes: &[UiNode]) -> Option<usize> {
    labeled(nodes, LINKED)?;
    labeled(nodes, LINK)?;
    Some(
        nodes
            .iter()
            .filter(|node| {
                has_prefix(
                    node,
                    &[
                        "Última atividade",
                        "Ativo agora",
                        "Ativa agora",
                        "Last active",
                        "Active now",
                    ],
                )
            })
            .count(),
    )
}

fn pairing_confirmed(nodes: &[UiNode], before: Option<usize>) -> bool {
    labeled(
        nodes,
        &[
            "Dispositivo conectado",
            "Aparelho conectado",
            "Device linked",
        ],
    )
    .is_some()
        || matches!((before, linked_count(nodes)), (Some(before), Some(after)) if after > before)
}

fn pairing_error(nodes: &[UiNode]) -> Option<&'static str> {
    if nodes.iter().any(|node| {
        has_prefix(
            node,
            &[
                "Código inválido",
                "Código incorreto",
                "Código expirado",
                "Código de conexão inválido",
                "O código expirou",
                "Incorrect code",
                "Invalid code",
                "Code expired",
            ],
        )
    }) {
        return Some("O WhatsApp recusou o código. Gere um novo código e tente novamente.");
    }
    if nodes.iter().any(|node| {
        has_prefix(
            node,
            &[
                "Não foi possível conectar",
                "Não foi possível vincular",
                "Couldn't link",
                "Could not link",
            ],
        )
    }) {
        return Some("O WhatsApp informou que não conseguiu conectar o dispositivo.");
    }
    None
}

fn tap(serial: &str, node: &UiNode) -> Result<(), String> {
    if !node.enabled || node.cx <= 0 || node.cy <= 0 {
        return Err("O controle de pareamento está indisponível na tela do WhatsApp.".into());
    }
    AdbManager::soft_tap(serial, node.cx, node.cy)
}

fn wait_for<T>(
    serial: &str,
    package: &str,
    timeout: Duration,
    check_pairing_error: bool,
    mut check: impl FnMut(&[UiNode]) -> Result<Option<T>, String>,
) -> Result<Option<T>, String> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let xml = AdbManager::ui_dump_until(serial, deadline);
        let mut nodes = AdbManager::ui_nodes(&xml);
        if nodes.iter().any(|node| {
            node.visible
                && (node.package == "com.android.systemui" || node.package == "android")
                && labels(node).iter().any(|text| {
                    let text = text.to_lowercase();
                    [
                        "biometr",
                        "impressão digital",
                        "fingerprint",
                        "verify your identity",
                        "confirme sua identidade",
                        "desbloquear para continuar",
                    ]
                    .iter()
                    .any(|marker| text.contains(*marker))
                })
        }) {
            return Err("O Android pediu autenticação. Confirme sua identidade no aparelho e tente novamente.".into());
        }
        nodes.retain(|node| {
            node.package == package
                || (node.package.is_empty()
                    && node.rid.starts_with(package)
                    && node.rid[package.len()..].starts_with(":id/"))
        });
        if check_pairing_error {
            if let Some(error) = pairing_error(&nodes) {
                return Err(error.into());
            }
        }
        if let Some(result) = check(&nodes)? {
            return Ok(Some(result));
        }
        sleep(Duration::from_millis(250));
    }
    Ok(None)
}

pub(super) fn pair(serial: &str, raw_code: &str) -> Result<(), String> {
    let code = normalize_code(raw_code)?;
    let _guard = AdbManager::lock_device_within(serial, Duration::from_secs(3))?;
    let target = AdbManager::resolve_target_serial(serial)?;
    let serial = target.as_str();
    let (package, user_id) = AdbManager::active_whatsapp_target(serial);
    AdbManager::execute_shell(
        serial,
        &AdbManager::wa_bring_fg_command(package, user_id),
        6,
    )?;

    let mut menu_opened = false;
    let mut linked_selected = false;
    let mut back_count = 0;
    let before = wait_for(serial, package, Duration::from_secs(18), false, |nodes| {
        if let Some(count) = linked_count(nodes) {
            if let Some(button) = labeled(nodes, LINK) {
                tap(serial, button)?;
                return Ok(Some(count));
            }
        }
        if let Some(entry) = labeled(nodes, LINKED).filter(|_| !linked_selected) {
            tap(serial, entry)?;
            linked_selected = true;
        } else if let Some(menu) = labeled(nodes, MENU).filter(|_| !menu_opened) {
            tap(serial, menu)?;
            menu_opened = true;
        } else if back_count < 3
            && (pairing_error(nodes).is_some()
                || code_prompt(nodes)
                || labeled(nodes, QR).is_some()
                || labeled(nodes, BY_PHONE).is_some()
                || nodes
                    .iter()
                    .any(|node| node.visible && AdbManager::wa_rid(node, "conversation_entry")))
        {
            AdbManager::send_keyevent(serial, 4)?;
            back_count += 1;
        }
        Ok(None)
    })?
    .ok_or("Não encontrei a opção Aparelhos conectados no WhatsApp.")?;

    let mut phone_option_selected = false;
    let mut field_tapped = false;
    wait_for(serial, package, Duration::from_secs(18), true, |nodes| {
        if code_prompt(nodes) {
            if let Some(input) = nodes.iter().find(|node| {
                node.visible && node.enabled && node.class.ends_with("EditText")
                    && node.cx > 0 && node.cy > 0
            }) {
                if input.focused {
                    if normalize_code(&input.text).is_ok() {
                        return Err("O campo já contém um código. Reabra a tela de pareamento e tente novamente.".into());
                    }
                    return Ok(Some(()));
                }
                if !field_tapped {
                    tap(serial, input)?;
                    field_tapped = true;
                }
            }
        } else if let Some(button) = labeled(nodes, BY_PHONE).filter(|_| !phone_option_selected) {
            tap(serial, button)?;
            phone_option_selected = true;
        }
        Ok(None)
    })?.ok_or("Não encontrei o campo do código. Confira a tela do WhatsApp no controle remoto.")?;

    // O código é ASCII. O caminho tecla a tecla evita a recuperação de acessibilidade.
    AdbManager::adb_type_ascii_per_key(serial, &code, &AdbManager::keystroke_schedule(&code))
        .map_err(|_| "Não foi possível digitar o código no WhatsApp.".to_string())?;

    let mut confirmed = false;
    wait_for(serial, package, Duration::from_secs(25), true, |nodes| {
        if pairing_confirmed(nodes, Some(before)) {
            return Ok(Some(()));
        }
        // Algumas versões enviam o código automaticamente na oitava tecla.
        if !confirmed && code_prompt(nodes) {
            if let Some(button) = labeled(nodes, CONFIRM).filter(|node| node.enabled) {
                tap(serial, button)?;
                confirmed = true;
            }
        }
        Ok(None)
    })?.ok_or_else(|| "O WhatsApp não confirmou a conexão. Confira a lista de aparelhos antes de tentar novamente.".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(labels: &[&str]) -> Vec<UiNode> {
        let xml = labels
            .iter()
            .map(|label| {
                format!(r#"<node package="com.whatsapp" text="{label}" bounds="[0,0][100,40]"/>"#)
            })
            .collect::<Vec<_>>()
            .join("");
        AdbManager::ui_nodes(&format!("<hierarchy>{xml}</hierarchy>"))
    }

    #[test]
    fn accepts_only_eight_ascii_characters_with_optional_middle_hyphen() {
        for raw in ["ab12cd34", "  Ab12-cD34\n"] {
            assert_eq!(normalize_code(raw).as_deref(), Ok("AB12CD34"));
        }
        for raw in [
            "AB12-CD3",
            "AB-12CD34",
            "AB12 CD34",
            "AB12-CD34-",
            "AB12-CD3É",
        ] {
            assert!(normalize_code(raw).is_err());
        }
    }

    #[test]
    fn returning_to_existing_device_list_is_not_success() {
        let before = screen(&[
            "Dispositivos conectados",
            "Conectar dispositivo",
            "Última atividade ontem",
        ]);
        let after = screen(&[
            "Dispositivos conectados",
            "Conectar dispositivo",
            "Ativo agora",
        ]);
        assert!(!pairing_confirmed(&after, linked_count(&before)));
        let after = screen(&[
            "Dispositivos conectados",
            "Conectar dispositivo",
            "Última atividade ontem",
            "Ativo agora",
        ]);
        assert!(pairing_confirmed(&after, linked_count(&before)));
        assert!(!pairing_confirmed(&after, None));
    }

    #[test]
    fn recognizes_invalid_code_and_ignores_sibling_app_labels() {
        let error = screen(&["Código incorreto"]);
        assert!(pairing_error(&error).is_some());
        let mut foreign = screen(&["Dispositivo conectado"]);
        foreign[0].package = "com.android.systemui".into();
        assert!(!pairing_confirmed(&foreign, Some(0)));
    }
}
